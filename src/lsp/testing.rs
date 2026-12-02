//! A scripted fake language server for tests, connected over an in-memory pipe.

use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf, duplex, split};

use crate::lsp::client::Client;
use crate::lsp::transport::{read_message, write_message};

/// The server end of the pipe. Dropping it closes the connection, which the
/// client sees as the server going away.
pub(crate) struct FakeServer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

pub(crate) fn connect() -> (Client, FakeServer) {
    let (client_end, server_end) = duplex(64 * 1024);
    let (client_read, client_write) = split(client_end);
    let (server_read, server_write) = split(server_end);

    let server = FakeServer {
        reader: BufReader::new(server_read),
        writer: server_write,
    };
    (Client::from_streams(client_read, client_write), server)
}

impl FakeServer {
    /// The next message the client sent.
    pub(crate) async fn recv(&mut self) -> Value {
        read_message(&mut self.reader)
            .await
            .expect("fake server failed to read")
            .expect("client closed the connection")
    }

    pub(crate) async fn send(&mut self, message: Value) {
        write_message(&mut self.writer, &message)
            .await
            .expect("fake server failed to write");
    }

    pub(crate) async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await;
    }

    pub(crate) async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await;
    }
}
