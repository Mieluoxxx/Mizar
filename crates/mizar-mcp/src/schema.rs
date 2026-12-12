use serde_json::{Value, json};

/// 只检查 schema 关键字，default/enum 等中的用户数据不是属性声明。
pub fn is_mcp_input_schema_declarable(schema: &Value) -> bool {
    match schema {
        Value::Array(items) => items.iter().all(is_mcp_input_schema_declarable),
        Value::Object(fields) => fields.iter().all(|(key, value)| match key.as_str() {
            "const" | "enum" | "default" | "examples" => true,
            "properties" => value.as_object().is_some_and(|props| {
                props.iter().all(|(name, child)| {
                    (1..=64).contains(&name.len())
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                        && is_mcp_input_schema_declarable(child)
                })
            }),
            "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => value
                .as_object()
                .is_some_and(|defs| defs.values().all(is_mcp_input_schema_declarable)),
            _ => is_mcp_input_schema_declarable(value),
        }),
        _ => true,
    }
}

// 包入 CallToolResult 后，原始本地指针仍需相对于 structuredContent 求值。
fn relocate(schema: &mut Value) {
    match schema {
        Value::Array(items) => items.iter_mut().for_each(relocate),
        Value::Object(fields) => {
            for (key, value) in fields {
                match key.as_str() {
                    "const" | "enum" | "default" | "examples" => (),
                    "$ref" => {
                        if let Some(r) = value.as_str()
                            && (r == "#" || r.starts_with("#/"))
                        {
                            *value = json!(format!("#/properties/structuredContent{}", &r[1..]));
                        }
                    }
                    "properties" | "$defs" | "definitions" | "dependencies"
                    | "patternProperties" | "dependentSchemas" => {
                        if let Some(props) = value.as_object_mut() {
                            props.values_mut().for_each(relocate)
                        }
                    }
                    _ => relocate(value),
                }
            }
        }
        _ => (),
    }
}

pub(super) fn result_schema(output: Option<Value>) -> Value {
    let mut output = output.unwrap_or_else(|| json!({}));
    relocate(&mut output);
    json!({"type":"object","required":["content"],"properties":{
        "content":{"type":"array","items":{"title":"McpContent","type":"object","required":["type"],"properties":{
            "type":{"enum":["text","image","audio","resource_link","resource"]},"text":{"type":"string"},"mimeType":{"type":"string"},"data":{"type":"string"}
        }}},
        "structuredContent":output,"isError":{"type":"boolean"}
    }})
}
