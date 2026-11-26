use std::time::Duration;

use octoii_ai::catalogue::{self, Model};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Error, Result};

const MODEL_DIRECTORY: &str = "https://openrouter.ai/api/v1/models";
const MAX_DIRECTORY_BYTES: usize = 4 * 1024 * 1024;

pub(super) async fn openrouter_models() -> Result<Vec<Model>> {
    let mut response = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?
        .get(MODEL_DIRECTORY)
        .send()
        .await?
        .error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_DIRECTORY_BYTES - body.len() {
            return Err(Error::InvalidService(
                "OpenRouter model directory exceeds the size limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    listed_models(&body)
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<Value>,
}

fn listed_models(body: &[u8]) -> Result<Vec<Model>> {
    let ModelList { data } = serde_json::from_slice(body)?;
    let models: Vec<_> = data
        .into_iter()
        .filter(|model| {
            model["architecture"]["output_modalities"]
                .as_array()
                .is_some_and(|modalities| modalities.iter().any(|modality| modality == "text"))
        })
        .map(|mut model| {
            model["octoii"] = json!({"provider": "openrouter", "kinds": ["text"]});
            model["max_completion_tokens"] = model["top_provider"]["max_completion_tokens"].clone();
            if model["reasoning"].is_null()
                && model["supported_parameters"]
                    .as_array()
                    .is_some_and(|parameters| {
                        parameters.iter().any(|parameter| parameter == "reasoning")
                    })
            {
                model["reasoning"] = json!({"mandatory": false});
            }
            model
        })
        .collect();
    Ok(catalogue::parse(&json!({"models": models}).to_string())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_directory_adds_unbundled_text_models_with_their_capabilities() {
        let models = listed_models(br#"{"data":[
            {"id":"test/unbundled-flash","name":"Flash","context_length":8192,
             "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
             "supported_parameters":["reasoning","tools"],"top_provider":{"max_completion_tokens":1024}},
            {"id":"test/non-text","architecture":{"output_modalities":["image"]}}
        ]}"#).unwrap();
        let [model] = models.as_slice() else {
            panic!("expected one text model")
        };
        assert_eq!(model.reference(), "openrouter/test/unbundled-flash");
        assert_eq!(model.context_length, Some(8192));
        assert_eq!(model.max_output_tokens, Some(1024));
        assert!(model.reads_images && model.reasoning.is_some() && model.takes("tools"));
    }
}
