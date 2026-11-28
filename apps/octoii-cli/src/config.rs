use std::path::Path;

use clap::{Args, Subcommand};
use octoii_client::ReadProfile;
use octoii_core::llm::ReasoningEffort;

use crate::{Result, connect};

#[derive(Args)]
pub(crate) struct Config {
    #[command(subcommand)]
    command: Option<ConfigCommand>,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Set the default model and its reasoning effort.
    Model {
        model: String,
        #[arg(long, value_parser = parse_reasoning_effort)]
        reasoning: Option<ReasoningEffort>,
    },
}

impl Config {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        if let Some(ConfigCommand::Model { model, reasoning }) = self.command {
            connect(directory)
                .await?
                .set_model_defaults(model, reasoning)
                .await?;
        }
        let preferences = ReadProfile::open(directory).await?.preferences().await?;
        println!(
            "{}",
            serde_json::json!({
                "model": preferences.model(),
                "reasoning": preferences.reasoning_for(preferences.model()),
            })
        );
        Ok(())
    }
}

fn parse_reasoning_effort(value: &str) -> std::result::Result<ReasoningEffort, serde_json::Error> {
    serde_json::from_value(serde_json::Value::String(value.into()))
}
