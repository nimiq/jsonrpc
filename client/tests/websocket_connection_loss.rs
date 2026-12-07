#![cfg(feature = "websocket-client")]
//! Regression tests for connection teardown in [`WebsocketClient`].
//!
//! When the websocket connection dies, every subscription stream must end and every in-flight
//! request must resolve with an error. Before this was fixed, both hung forever because the
//! senders lived in maps owned by the client, which the reader task could not drop.

use std::{future::Future, sync::Arc, time::Duration};

use futures::{sink::SinkExt, stream::StreamExt};
use nimiq_jsonrpc_client::{websocket::WebsocketClient, Client};
use nimiq_jsonrpc_core::SubscriptionId;
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use tokio_tungstenite::{accept_async, tungstenite::Message, WebSocketStream};
use url::Url;

/// Fails the test instead of hanging forever. The assertions below are on the values the client
/// produces, never on this timeout firing.
async fn bounded<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), f)
        .await
        .expect("client did not react to the connection being closed")
}

/// Reads the next JSON-RPC message the client sent.
async fn next_request(ws: &mut WebSocketStream<TcpStream>) -> Value {
    loop {
        let message = ws
            .next()
            .await
            .expect("client closed the connection")
            .expect("websocket error");

        match message {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Binary(bytes) => return serde_json::from_slice(&bytes).unwrap(),
            _ => continue,
        }
    }
}

async fn respond(ws: &mut WebSocketStream<TcpStream>, id: &Value, result: Value) {
    let response = json!({ "jsonrpc": "2.0", "result": result, "id": id });
    ws.send(Message::text(response.to_string())).await.unwrap();
}

async fn notify(ws: &mut WebSocketStream<TcpStream>, subscription: u64, result: Value) {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "notification",
        "params": { "subscription": subscription, "result": result },
    });
    ws.send(Message::text(notification.to_string()))
        .await
        .unwrap();
}

/// Answers the subscribe call, then waits for the client's next call before answering it too.
/// The client makes that call only once it connected the stream, so that notifications sent
/// after this returns can't arrive before there is a stream to deliver them to.
async fn accept_subscription(ws: &mut WebSocketStream<TcpStream>) {
    let request = next_request(ws).await;
    respond(ws, &request["id"], json!(1)).await;

    let request = next_request(ws).await;
    respond(ws, &request["id"], json!(true)).await;
}

/// Binds a server on a random port and hands each accepted connection to `handler`.
async fn serve<F, Fut>(handler: F) -> Url
where
    F: FnOnce(WebSocketStream<TcpStream>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("ws://{}/", listener.local_addr().unwrap())).unwrap();

    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        handler(accept_async(tcp).await.unwrap()).await;
    });

    url
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_loss_ends_streams_and_fails_pending_requests() {
    let url = serve(|mut ws| async move {
        // The subscribe call, which we answer with the subscription ID.
        let request = next_request(&mut ws).await;
        respond(&mut ws, &request["id"], json!(1)).await;

        // The second call is never answered: it is the request that must be in flight when the
        // connection dies.
        let _ = next_request(&mut ws).await;

        // Prove the subscription is live, then drop the TCP connection without a close handshake.
        notify(&mut ws, 1, json!(42)).await;
        drop(ws);
    })
    .await;

    let client = Arc::new(WebsocketClient::with_url(url).await.unwrap());

    let subscription: u64 = client.send_request("subscribe", &()).await.unwrap();
    let mut stream = client
        .connect_stream::<u64>(SubscriptionId::Number(subscription))
        .await;

    let pending = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.send_request::<_, u64>("never_answered", &()).await }
    });

    assert_eq!(bounded(stream.next()).await, Some(42));

    // The connection is gone: the stream must end and the in-flight request must fail.
    assert_eq!(bounded(stream.next()).await, None);
    assert!(bounded(pending).await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_close_ends_streams_and_fails_pending_requests() {
    let (received_tx, received_rx) = oneshot::channel();

    let url = serve(|mut ws| async move {
        let request = next_request(&mut ws).await;
        respond(&mut ws, &request["id"], json!(1)).await;

        // Report the second call, so that the test knows it is in flight before closing. It is
        // never answered, and neither is the close frame.
        let _ = next_request(&mut ws).await;
        received_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    })
    .await;

    let client = Arc::new(WebsocketClient::with_url(url).await.unwrap());

    let subscription: u64 = client.send_request("subscribe", &()).await.unwrap();
    let mut stream = client
        .connect_stream::<u64>(SubscriptionId::Number(subscription))
        .await;

    let pending = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.send_request::<_, u64>("never_answered", &()).await }
    });

    bounded(received_rx).await.unwrap();
    client.close().await;

    assert_eq!(bounded(stream.next()).await, None);
    assert!(bounded(pending).await.unwrap().is_err());

    // A closed client must fail fast rather than register into a dead connection.
    assert!(bounded(client.send_request::<_, u64>("after_close", &()))
        .await
        .is_err());
    let mut after_close = client
        .connect_stream::<u64>(SubscriptionId::Number(2))
        .await;
    assert_eq!(bounded(after_close.next()).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_loss_is_observable_without_a_pending_request() {
    let url = serve(|mut ws| async move {
        let request = next_request(&mut ws).await;
        respond(&mut ws, &request["id"], json!(1)).await;

        // Drop the TCP connection without a close handshake.
        drop(ws);
    })
    .await;

    let client = WebsocketClient::with_url(url).await.unwrap();
    assert!(!client.is_closed());

    let _: u64 = client.send_request("subscribe", &()).await.unwrap();

    bounded(client.closed()).await;
    assert!(client.is_closed());
}

/// A notification the client can't parse must not kill the reader task: with the task gone,
/// the connection dying afterwards would never be noticed.
#[tokio::test(flavor = "multi_thread")]
async fn malformed_notification_does_not_kill_the_reader() {
    let url = serve(|mut ws| async move {
        accept_subscription(&mut ws).await;

        let malformed =
            json!({ "jsonrpc": "2.0", "method": "notification", "params": { "nope": true } });
        ws.send(Message::text(malformed.to_string())).await.unwrap();

        // Delivering this proves the reader survived, then drop the TCP connection.
        notify(&mut ws, 1, json!(42)).await;
        drop(ws);
    })
    .await;

    let client = WebsocketClient::with_url(url).await.unwrap();

    let subscription: u64 = client.send_request("subscribe", &()).await.unwrap();
    let mut stream = client
        .connect_stream::<u64>(SubscriptionId::Number(subscription))
        .await;
    let _: bool = client.send_request("stream_connected", &()).await.unwrap();

    assert_eq!(bounded(stream.next()).await, Some(42));
    assert_eq!(bounded(stream.next()).await, None);
    bounded(client.closed()).await;
}

/// A subscriber that stops polling its stream fills up its channel and parks the reader task on
/// it. That must not block `close()`, which needs the same map the reader is delivering from.
#[tokio::test(flavor = "multi_thread")]
async fn close_returns_while_the_reader_is_stuck_on_a_full_stream() {
    let (sent_tx, sent_rx) = oneshot::channel();

    let url = serve(|mut ws| async move {
        accept_subscription(&mut ws).await;

        // More than the stream's channel can buffer.
        for i in 0..32 {
            notify(&mut ws, 1, json!(i)).await;
        }
        sent_tx.send(()).unwrap();

        std::future::pending::<()>().await;
    })
    .await;

    let client = WebsocketClient::with_url(url).await.unwrap();

    let subscription: u64 = client.send_request("subscribe", &()).await.unwrap();
    let mut stream = client
        .connect_stream::<u64>(SubscriptionId::Number(subscription))
        .await;
    let _: bool = client.send_request("stream_connected", &()).await.unwrap();

    // Prove the notifications flow, then leave the stream unpolled and give the reader time to
    // park on its full channel. The sleep only affects how reliably a regression is detected:
    // `close()` must return no matter what state the reader is in.
    assert_eq!(bounded(stream.next()).await, Some(0));
    bounded(sent_rx).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    bounded(client.close()).await;
    assert!(client.is_closed());
}

/// Dropping the client must release the connection even if the peer never closes it, and must
/// end the streams the client handed out, which would otherwise outlive it.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_client_releases_the_connection() {
    let (released_tx, released_rx) = oneshot::channel();

    let url = serve(|mut ws| async move {
        let request = next_request(&mut ws).await;
        respond(&mut ws, &request["id"], json!(1)).await;

        // Never close from this side: the connection only ends if the client releases it.
        while let Some(Ok(_)) = ws.next().await {}
        released_tx.send(()).unwrap();
    })
    .await;

    let client = WebsocketClient::with_url(url).await.unwrap();

    let subscription: u64 = client.send_request("subscribe", &()).await.unwrap();
    let mut stream = client
        .connect_stream::<u64>(SubscriptionId::Number(subscription))
        .await;

    drop(client);

    assert_eq!(bounded(stream.next()).await, None);
    bounded(released_rx).await.unwrap();
}

/// A peer that is alive but doesn't read lets the socket's write buffer fill up. A request whose
/// send is stalled on that holds the sink, and `close()` must return anyway instead of waiting
/// to send its close frame.
#[tokio::test(flavor = "multi_thread")]
async fn close_returns_while_a_request_is_stalled_on_a_full_write_buffer() {
    let url = serve(|ws| async move {
        // Keep the connection open, but never read from it.
        let _ws = ws;
        std::future::pending::<()>().await;
    })
    .await;

    let client = Arc::new(WebsocketClient::with_url(url).await.unwrap());

    // More than the socket buffers of both ends hold on Linux. (Loopback buffers on Windows can
    // take it all, and there the send doesn't stall.)
    let stalled = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            let params = "x".repeat(16 * 1024 * 1024);
            client.send_request::<_, u64>("stalled", &params).await
        }
    });

    // The sleep only affects how reliably a regression is detected: `close()` must return no
    // matter how far the stalled send got.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(!stalled.is_finished(), "the request was expected to stall");

    bounded(client.close()).await;
    assert!(client.is_closed());

    stalled.abort();
}
