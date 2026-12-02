//! Keeps the server's copy of each queried file in step with the file on disk.
//!
//! LSP allows `textDocument/didOpen` once per document. Sending it again for a
//! document that is already open is a protocol error, and the server is free to
//! ignore the new text. So the first query for a file opens it, and a later query
//! sends `didChange` with the next version, and only if the text is different.

use std::collections::HashMap;

use anyhow::Result;
use serde_json::json;
use tokio::sync::Mutex;

use crate::lsp::client::Client;

const LANGUAGE_ID: &str = "rust";

struct OpenDocument {
    version: i64,
    text: String,
}

/// The documents this client has opened on the server, keyed by URI.
#[derive(Default)]
pub struct Documents {
    open: Mutex<HashMap<String, OpenDocument>>,
}

impl Documents {
    pub fn new() -> Self {
        Self::default()
    }

    /// Make the server's copy of `uri` match `text`.
    pub async fn sync(&self, client: &Client, uri: &str, text: &str) -> Result<()> {
        // Held across the send, so concurrent calls for one file reach the server
        // in version order.
        let mut open = self.open.lock().await;

        match open.get_mut(uri) {
            Some(document) if document.text == text => {}
            Some(document) => {
                let version = document.version + 1;
                client
                    .notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": uri, "version": version },
                            // A change with no range replaces the whole document.
                            "contentChanges": [{ "text": text }],
                        }),
                    )
                    .await?;
                document.version = version;
                document.text = text.to_owned();
            }
            None => {
                client
                    .notify(
                        "textDocument/didOpen",
                        json!({
                            "textDocument": {
                                "uri": uri,
                                "languageId": LANGUAGE_ID,
                                "version": 1,
                                "text": text,
                            }
                        }),
                    )
                    .await?;
                let document = OpenDocument {
                    version: 1,
                    text: text.to_owned(),
                };
                open.insert(uri.to_owned(), document);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::Documents;
    use crate::lsp::testing::connect;

    const LIMIT: Duration = Duration::from_secs(5);
    const URI: &str = "file:///workspace/src/main.rs";

    #[tokio::test]
    async fn opens_once_then_sends_changes_only_when_the_text_differs() {
        let (client, mut server) = connect();
        let documents = Documents::new();

        documents.sync(&client, URI, "fn main() {}").await.unwrap();
        // Unchanged text: nothing may be sent, or the next message below would be
        // a second didOpen instead of the didChange.
        documents.sync(&client, URI, "fn main() {}").await.unwrap();
        documents
            .sync(&client, URI, "fn main() { run() }")
            .await
            .unwrap();
        documents
            .sync(&client, URI, "fn main() { stop() }")
            .await
            .unwrap();

        let opened = timeout(LIMIT, server.recv()).await.unwrap();
        assert_eq!(opened["method"], "textDocument/didOpen");
        assert_eq!(opened["params"]["textDocument"]["uri"], URI);
        assert_eq!(opened["params"]["textDocument"]["version"], 1);
        assert_eq!(opened["params"]["textDocument"]["text"], "fn main() {}");

        for (version, text) in [(2, "fn main() { run() }"), (3, "fn main() { stop() }")] {
            let changed = timeout(LIMIT, server.recv()).await.unwrap();
            assert_eq!(changed["method"], "textDocument/didChange");
            assert_eq!(changed["params"]["textDocument"]["version"], version);
            assert_eq!(changed["params"]["contentChanges"][0]["text"], text);
        }
    }

    #[tokio::test]
    async fn each_document_has_its_own_version() {
        let (client, mut server) = connect();
        let documents = Documents::new();

        documents.sync(&client, URI, "a").await.unwrap();
        documents
            .sync(&client, "file:///workspace/src/lib.rs", "b")
            .await
            .unwrap();

        for _ in 0..2 {
            let opened = timeout(LIMIT, server.recv()).await.unwrap();
            assert_eq!(opened["method"], "textDocument/didOpen");
            assert_eq!(opened["params"]["textDocument"]["version"], 1);
        }
    }
}
