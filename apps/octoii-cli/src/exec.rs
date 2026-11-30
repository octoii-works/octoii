//! Public CLI and private MCP stdio transport share one daemon request.

mod stdio;

use std::{env, io, path::Path};

use clap::Args;
use octoii_client::ipc::{CodeModeRequest, execute_code_mode};
use octoii_core::agent::{CodeModeOperation, CodeModeReceipt, CodeModeStatus};
use serde_json::{Value, json};

#[derive(Args)]
pub(crate) struct Exec {
    #[arg(
        required_unless_present = "mcp",
        conflicts_with = "mcp",
        value_name = "JS"
    )]
    code: Option<String>,
    #[arg(long, conflicts_with = "mcp")]
    idempotency_key: Option<String>,
    #[arg(long, hide = true)]
    mcp: bool,
}

impl Exec {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let token = env::var("OCTOII_CODEMODE_TOKEN").map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this process has no conversation capability",
            )
        })?;
        if self.mcp {
            return stdio::serve(directory, &token).await;
        }
        let code = self.code.expect("Clap requires script source");
        let id = self.idempotency_key.unwrap_or_else(invocation_id);
        let receipt = run(directory, &token, &id, CodeModeOperation::Execute { code }).await?;
        println!("{}", receipt_body(&id, receipt));
        Ok(())
    }
}

async fn run(
    directory: &Path,
    token: &str,
    idempotency_key: &str,
    operation: CodeModeOperation,
) -> octoii_client::Result<CodeModeReceipt> {
    execute_code_mode(
        directory,
        CodeModeRequest {
            token: token.into(),
            idempotency_key: idempotency_key.into(),
            operation,
        },
    )
    .await
}

fn invocation_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn receipt_body(id: &str, receipt: CodeModeReceipt) -> Value {
    match receipt.status {
        CodeModeStatus::Pending => {
            json!({"status":"pending","idempotency_key":id,"next":"end_turn"})
        }
        CodeModeStatus::Complete { output, is_error } => {
            json!({"status":"complete","idempotency_key":id,"is_error":is_error,"output":output})
        }
        CodeModeStatus::Unknown { reason } => {
            json!({"status":"unknown","idempotency_key":id,"reason":reason})
        }
    }
}
