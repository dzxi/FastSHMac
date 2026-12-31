/// Rewrites a generated input schema into the plain subset that strict function-calling
/// validators accept (#209): no `$schema`, `$defs`/`$ref`, nullable type arrays or Rust integer
/// formats. Optional fields stay optional, and an explicit `null` is still accepted as omitted.
fn plain_input_schema(schema: &rmcp::model::JsonObject) -> rmcp::model::JsonObject {
    use serde_json::Value;
    fn simplify(node: &mut Value, defs: &rmcp::model::JsonObject) {
        let Some(obj) = node.as_object_mut() else {
            return;
        };
        let target = obj.get("$ref").and_then(Value::as_str);
        let target = target
            .and_then(|r| defs.get(r.strip_prefix("#/$defs/")?))
            .cloned();
        if let Some(Value::Object(target)) = target {
            obj.remove("$ref");
            for (key, value) in target {
                // Keywords next to the reference are the more specific ones.
                obj.entry(key).or_insert(value);
            }
        }
        if let Some(Value::Array(types)) = obj.get_mut("type") {
            types.retain(|t| t != "null");
            if types.len() == 1 {
                let only = types.remove(0);
                obj.insert("type".into(), only);
            }
        }
        if obj
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|f| f.starts_with("uint"))
        {
            obj.remove("format");
        }
        // Only these hold schemas; a property may itself be called `type` or `format`.
        if let Some(Value::Object(properties)) = obj.get_mut("properties") {
            properties.values_mut().for_each(|p| simplify(p, defs));
        }
        if let Some(items) = obj.get_mut("items") {
            simplify(items, defs);
        }
    }
    let mut plain = schema.clone();
    for key in ["$schema", "title"] {
        plain.remove(key);
    }
    let defs = match plain.remove("$defs") {
        Some(Value::Object(defs)) => defs,
        _ => Default::default(),
    };
    let mut node = Value::Object(plain);
    simplify(&mut node, &defs);
    match node {
        Value::Object(plain) => plain,
        _ => unreachable!("simplify keeps objects"),
    }
}
