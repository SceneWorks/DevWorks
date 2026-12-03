//! ACP v1 uses one UTF-8 JSON-RPC message per line on the owned stdio pipes.
use super::RuntimeFault;
use devworks_core::framing::{MAX_FRAME_BYTES, parse};
use serde_json::{Value, json};
use std::time::Duration;
struct Output(Vec<u8>);
impl std::io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_FRAME_BYTES - self.0.len() {
            return Err(std::io::Error::other("ACP frame exceeds the byte limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub(super) fn nonce() -> Result<String, RuntimeFault> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| RuntimeFault::RequestIdUnavailable)?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub(super) struct Wire<R, W> {
    read: BufReader<R>,
    pub(super) write: W,
    pending: Vec<u8>,
}
impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Wire<R, W> {
    pub(super) fn new(read: R, write: W) -> Self {
        Self {
            read: BufReader::new(read),
            write,
            pending: Vec::new(),
        }
    }

    /// Safe to suspend in select!: every consumed byte is retained until a whole line is parsed.
    pub(super) async fn read(&mut self) -> Result<Value, RuntimeFault> {
        loop {
            let bytes = self
                .read
                .fill_buf()
                .await
                .map_err(|_| RuntimeFault::Disconnected)?;
            if bytes.is_empty() {
                return Err(RuntimeFault::Disconnected);
            }
            let newline = bytes.iter().position(|b| *b == b'\n');
            let count = newline.unwrap_or(bytes.len());
            if count > MAX_FRAME_BYTES - self.pending.len() {
                return Err(RuntimeFault::InvalidFrame);
            }
            self.pending.extend_from_slice(&bytes[..count]);
            self.read.consume(count + usize::from(newline.is_some()));
            if newline.is_some() {
                let value = parse(&self.pending).map_err(|_| RuntimeFault::InvalidFrame)?;
                self.pending.clear();
                if value["jsonrpc"] != "2.0" {
                    return Err(RuntimeFault::InvalidFrame);
                }
                return Ok(value);
            }
        }
    }

    pub(super) async fn send(&mut self, message: Value) -> Result<(), RuntimeFault> {
        let mut output = Output(Vec::new());
        serde_json::to_writer(&mut output, &message).map_err(|_| RuntimeFault::InvalidInput)?;
        let mut bytes = output.0;
        bytes.push(b'\n');
        tokio::time::timeout(Duration::from_secs(5), async {
            self.write.write_all(&bytes).await?;
            self.write.flush().await
        })
        .await
        .map_err(|_| RuntimeFault::Deadline)?
        .map_err(|_| RuntimeFault::Disconnected)
    }

    pub(super) async fn request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<String, RuntimeFault> {
        let id = nonce()?;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    pub(super) async fn call(
        &mut self,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, RuntimeFault> {
        tokio::time::timeout(budget, async {
            let id = self.request(method, params).await?;
            let frame = self.read().await?;
            response(frame, &id)
        })
        .await
        .map_err(|_| RuntimeFault::Deadline)?
    }

    pub(super) async fn reject(&mut self, id: &Value, code: i64) -> Result<(), RuntimeFault> {
        self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":"Request not supported in this scope"}})).await
    }

    pub(super) async fn answer(&mut self, id: &Value, result: Value) -> Result<(), RuntimeFault> {
        self.send(json!({"jsonrpc":"2.0","id":id,"result":result}))
            .await
    }
}

pub(super) fn response(mut value: Value, id: &str) -> Result<Value, RuntimeFault> {
    if value["id"].as_str() != Some(id)
        || value.get("method").is_some()
        || value.get("error").is_some() == value.get("result").is_some()
    {
        return Err(RuntimeFault::InvalidFrame);
    }
    if let Some(error) = value.get("error") {
        let code = error["code"]
            .as_i64()
            .filter(|_| error["message"].is_string())
            .ok_or(RuntimeFault::InvalidFrame)?;
        return Err(match code {
            -32000 => RuntimeFault::SignedOut,
            -32002 => RuntimeFault::ResourceUnavailable,
            -32601 => RuntimeFault::IncompatibleRuntime,
            -32602 => RuntimeFault::InvalidInput,
            _ if reported_quota_violation(&error["data"]) => RuntimeFault::QuotaLimited,
            _ => RuntimeFault::ProviderError(code),
        });
    }
    Ok(value["result"].take())
}

/// Google RPC carries typed quota details when the provider preserves them.
/// A numeric 429, a capacity error or free-form text alone is ambiguous.
fn reported_quota_violation(data: &Value) -> bool {
    let status = data.get("error").unwrap_or(data);
    (status["code"] == 8 || (status["code"] == 429 && status["status"] == "RESOURCE_EXHAUSTED"))
        && status["details"].as_array().is_some_and(|details| {
            details.iter().any(|detail| {
                detail["@type"] == "type.googleapis.com/google.rpc.QuotaFailure"
                    && detail["violations"]
                        .as_array()
                        .is_some_and(|v| !v.is_empty() && v.iter().all(Value::is_object))
            })
        })
}
