use serde_json::json;

use super::EvalTool;
use crate::tool::Registry;
use jcode_tool_core::Tool;

#[test]
fn test_eval_tool_name() {
    let registry = Registry::empty();
    let tool = EvalTool::new(registry);
    assert_eq!(tool.name(), "eval");
}

#[test]
fn test_eval_tool_description() {
    let registry = Registry::empty();
    let tool = EvalTool::new(registry);
    assert!(tool.description().contains("Python"));
    assert!(tool.description().contains("cell"));
}

#[test]
fn test_eval_parameters_schema() {
    let registry = Registry::empty();
    let tool = EvalTool::new(registry);
    let schema = tool.parameters_schema();
    assert_eq!(schema["type"], "object");

    let props = schema["properties"].as_object().unwrap();
    assert!(props.contains_key("cell"));
    assert!(props.contains_key("code"));
    assert!(props.contains_key("restart"));

    assert_eq!(props["cell"]["enum"], json!(["py", "js"]));

    let required = schema["required"].as_array().unwrap();
    assert!(required.contains(&json!("code")));
}
