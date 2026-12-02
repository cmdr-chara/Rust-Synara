use super::{acp_args_from_text, acp_args_to_text, acp_model_slugs_from_text, acp_model_slugs_to_text};
use serde_json::Value;

#[test]
fn acp_args_round_trip_quotes() {
    assert_eq!(
        acp_args_from_text("acp --verbose \"path with space\" plain"),
        vec!["acp", "--verbose", "path with space", "plain"]
    );
    assert_eq!(acp_args_from_text(""), Vec::<String>::new());
    assert_eq!(acp_args_from_text("'single quoted'"), vec!["single quoted"]);
    let args: Vec<Value> = ["acp", "path with space", "plain"]
        .iter()
        .map(|s| Value::String(s.to_string()))
        .collect();
    let text = acp_args_to_text(&args);
    let round: Vec<String> = acp_args_from_text(&text);
    assert_eq!(round, vec!["acp", "path with space", "plain"]);
}

#[test]
fn acp_model_slugs_parse_and_format() {
    let models = acp_model_slugs_from_text("provider/model, provider/other-model  provider/model");
    assert_eq!(models.len(), 2);
    assert_eq!(
        acp_model_slugs_to_text(&models),
        "provider/model, provider/other-model"
    );
}
