use std::net::{Ipv4Addr, SocketAddr};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

use super::*;

struct Exchange<'a> {
    line: &'a str,
    body: Option<Value>,
    last_event_id: Option<&'a str>,
    status: &'a str,
    content_type: &'a str,
    response: &'a str,
}

impl<'a> Exchange<'a> {
    fn json(line: &'a str, status: &'a str, response: &'a str) -> Self {
        Self {
            line,
            body: None,
            last_event_id: None,
            status,
            content_type: "application/json",
            response,
        }
    }
}

async fn serve(listener: TcpListener, exchanges: Vec<Exchange<'_>>) {
    for exchange in exchanges {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), exchange.line);
        let mut headers = header::HeaderMap::new();
        loop {
            line.clear();
            assert!(socket.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(
                header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                header::HeaderValue::from_str(value.trim()).unwrap(),
            );
        }
        assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-user-key");
        assert_eq!(
            headers
                .get("last-event-id")
                .map(|value| value.to_str().unwrap()),
            exchange.last_event_id
        );
        if exchange.line.contains("/stream ") {
            assert_eq!(headers[header::ACCEPT], "text/event-stream");
        }
        let length = headers
            .get(header::CONTENT_LENGTH)
            .map_or(0, |value| value.to_str().unwrap().parse::<usize>().unwrap());
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.unwrap();
        match exchange.body {
            Some(expected) => {
                assert_eq!(headers[header::CONTENT_TYPE], "application/json");
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
            }
            None => assert!(body.is_empty()),
        }
        let response =
            format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            exchange.status, exchange.content_type, exchange.response.len(), exchange.response
        );
        socket
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn v1_lifecycle_over_loopback() {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let client = Client {
        fixture_origin: Some(Url::parse(&format!("http://{address}")).unwrap()),
        ..Client::with_builder(
            "fixture-user-key".into(),
            reqwest::Client::builder().no_proxy(),
        )
        .unwrap()
    };
    let server = tokio::spawn(serve(
        listener,
        vec![
            Exchange::json(
                "GET /v1/models HTTP/1.1",
                "200 OK",
                r#"{"items":[{"id":"composer-2","displayName":"Composer 2","aliases":["composer"]}]}"#,
            ),
            Exchange {
                body: Some(json!({
                    "prompt": {"text": "Update README"},
                    "model": {"id": "composer-2"},
                    "repos": [{"url": "https://github.com/example/repo", "startingRef": "staging"}],
                    "env": {"type": "machine", "name": "build-mac"},
                    "workOnCurrentBranch": false,
                    "autoCreatePR": false
                })),
                ..Exchange::json(
                    "POST /v1/agents HTTP/1.1",
                    "201 Created",
                    r#"{"agent":{"id":"bc-fixture"},"run":{"id":"run-first"}}"#,
                )
            },
            Exchange {
                line: "GET /v1/agents/bc-fixture/runs/run-first/stream HTTP/1.1",
                body: None,
                last_event_id: Some("opaque-start"),
                status: "200 OK",
                content_type: "text/event-stream",
                response: concat!(
                    "event: status\ndata: {\"status\":\"RUNNING\"}\n\n",
                    "id: opaque-final\nevent: result\ndata: {\"status\":\"FINISHED\"}\n\n",
                    "id: opaque-final\nevent: done\ndata: {}\n\n"
                ),
            },
            Exchange {
                last_event_id: Some("opaque-expired"),
                ..Exchange::json(
                    "GET /v1/agents/bc-fixture/runs/run-first/stream HTTP/1.1",
                    "410 Gone",
                    r#"{"error":{"code":"stream_expired"}}"#,
                )
            },
            Exchange::json(
                "GET /v1/agents/bc-fixture/runs/run-first HTTP/1.1",
                "200 OK",
                r#"{"id":"run-first","status":"FINISHED","result":"Updated README"}"#,
            ),
            Exchange {
                body: Some(json!({"prompt": {"text": "Add usage instructions"}})),
                ..Exchange::json(
                    "POST /v1/agents/bc-fixture/runs HTTP/1.1",
                    "201 Created",
                    r#"{"run":{"id":"run-second"}}"#,
                )
            },
            Exchange::json(
                "POST /v1/agents/bc-fixture/runs/run-second/cancel HTTP/1.1",
                "200 OK",
                r#"{"id":"run-second"}"#,
            ),
            Exchange::json(
                "GET /v1/models HTTP/1.1",
                "401 Unauthorized",
                r#"{"message":"echoes fixture-user-key"}"#,
            ),
        ],
    ));

    tokio::time::timeout(Duration::from_secs(5), async {
        let models = client.models().await.unwrap();
        assert_eq!(models, ["composer-2"]);
        let (agent, run) = client
            .create(
                "Update README",
                "https://github.com/example/repo",
                "staging",
                &models[0],
                "machine",
                "build-mac",
            )
            .await
            .unwrap();
        assert_eq!(agent, "bc-fixture");
        assert_eq!(run, "run-first");
        let (tx, mut rx) = mpsc::channel(4);
        client
            .stream(&agent, &run, Some("opaque-start"), tx)
            .await
            .unwrap();
        let status = rx.recv().await.unwrap();
        assert_eq!(status.kind, "status");
        assert_eq!(status.id, None);
        let result = rx.recv().await.unwrap();
        assert_eq!(result.kind, "result");
        assert_eq!(result.id.as_deref(), Some("opaque-final"));
        assert_eq!(result.data["status"], "FINISHED");
        assert_eq!(rx.recv().await.unwrap().kind, "done");

        let (tx, mut rx) = mpsc::channel(1);
        client
            .stream(&agent, &run, Some("opaque-expired"), tx)
            .await
            .unwrap();
        assert_eq!(rx.recv().await.unwrap().kind, "expired");
        assert_eq!(
            client.get(&agent, &run).await.unwrap()["result"],
            "Updated README"
        );
        let next = client
            .followup(&agent, "Add usage instructions")
            .await
            .unwrap();
        assert_eq!(next, "run-second");
        client.cancel(&agent, &next).await.unwrap();
        let error = client.models().await.unwrap_err();
        assert!(rejected(&error));
        assert_eq!(error.to_string(), "Grok Build Cloud returned HTTP 401");
        assert!(!rejected(
            &check_status(StatusCode::INTERNAL_SERVER_ERROR).unwrap_err()
        ));
        server.await.unwrap();
    })
    .await
    .expect("loopback fixture timed out");
}
