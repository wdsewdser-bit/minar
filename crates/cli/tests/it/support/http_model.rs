//! A provider of the interface chat completions, for a server in another process.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};

use serde_json::{json, Value};

/// Gives every request this answer. Returns the address of the provider, which is there until the test program ends.
pub fn http_model(answer: &str) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let chunk = |delta: Value, finish_reason: Value| {
        let choice = json!({"index": 0, "delta": delta, "finish_reason": finish_reason});
        let chunk = json!({"id": "1", "object": "chat.completion.chunk", "model": "test", "choices": [choice]});
        format!("data: {chunk}\n\n")
    };
    let body = chunk(json!({"content": answer}), Value::Null) + &chunk(json!({}), json!("stop")) + "data: [DONE]\n\n";
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close";
    let reply = format!("{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let reply = reply.clone();
            // A connection on which nothing comes holds up nobody else.
            std::thread::spawn(move || serve(&stream.unwrap(), &reply));
        }
    });
    format!("http://{address}/v1")
}

fn serve(mut stream: &TcpStream, reply: &str) {
    let mut request = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if request.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let _ = io::copy(&mut request.take(length), &mut io::sink());
    let _ = stream.write_all(reply.as_bytes());
}
