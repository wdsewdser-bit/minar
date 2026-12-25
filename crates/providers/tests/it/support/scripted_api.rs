//! A real HTTP server for tests: scripted answers, and what it was asked.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Gives these answers in turn, each on a connection of its own.
pub struct ScriptedApi {
    pub url: String,
    requests: tokio::task::JoinHandle<Vec<String>>,
}

impl ScriptedApi {
    /// An answer is its status line without the protocol, and its body.
    pub async fn new<B: Into<String>>(answers: impl IntoIterator<Item = (&'static str, B)>) -> Self {
        let answers: Vec<(&str, String)> = answers.into_iter().map(|(status, body)| (status, body.into())).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in answers {
                let (mut connection, _) = listener.accept().await.unwrap();
                requests.push(whole_request(&mut connection).await);
                let head = format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                connection.write_all((head + &body).as_bytes()).await.unwrap();
            }
            requests
        });
        Self { url, requests }
    }

    /// The requests, when every answer was given. The header names are in lower case.
    pub async fn requests(self) -> Vec<String> {
        let limit = std::time::Duration::from_secs(30);
        tokio::time::timeout(limit, self.requests).await.expect("an expected request did not come").unwrap()
    }
}

async fn whole_request(connection: &mut TcpStream) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(connection.read_u8().await.unwrap());
    }
    let length = header(&String::from_utf8_lossy(&request), "content-length").map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    connection.read_exact(&mut body).await.unwrap();
    request.extend(body);
    String::from_utf8(request).unwrap()
}

/// The value of a header of a recorded request.
pub fn header(request: &str, name: &str) -> Option<String> {
    let head = request.split("\r\n\r\n").next()?;
    let (_, value) = head.lines().skip(1).filter_map(|line| line.split_once(':')).find(|(n, _)| *n == name)?;
    Some(value.trim().to_owned())
}
