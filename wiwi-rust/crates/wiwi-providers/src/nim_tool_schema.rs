//! Port of `wiwi/providers/nim_tool_schema.py` — NVIDIA NIM tool schema
//! sanitization: boolean subschemas stripped, unsafe parameter names aliased.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{Map, Value};

const SCHEMA_VALUE_KEYS: &[&str] = &[
    "additionalProperties",
    "not",
    "contains",
    "propertyNames",
    "if",
    "then",
    "else",
    "items",
];
const SCHEMA_LIST_KEYS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];
const SCHEMA_MAP_KEYS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
const UNSAFE_PARAM_NAMES: &[&str] = &["type"];
const ALIAS_PREFIX: &str = "_nim_arg_";

/// Port of `_declared_prop_names`.
fn declared_prop_names(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Array(items) => {
            for v in items {
                declared_prop_names(v, out);
            }
        }
        Value::Object(obj) => {
            if let Some(Value::Object(props)) = obj.get("properties") {
                for (k, schema) in props {
                    out.insert(k.clone());
                    declared_prop_names(schema, out);
                }
            }
            for key in [SCHEMA_VALUE_KEYS, SCHEMA_LIST_KEYS, SCHEMA_MAP_KEYS].concat() {
                if let Some(v) = obj.get(key) {
                    declared_prop_names(v, out);
                }
            }
        }
        _ => {}
    }
}

/// Port of `declared_prop_names` — `{tool_name: {declared property names}}`.
pub fn declared_props(tools: &[Value]) -> HashMap<String, HashSet<String>> {
    let mut result = HashMap::new();
    for tool in tools {
        let Some(tool) = tool.as_object() else {
            continue;
        };
        let Some(fn_) = tool.get("function").and_then(Value::as_object) else {
            continue;
        };
        let Some(name) = fn_
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Some(params) = fn_.get("parameters").and_then(Value::as_object) else {
            continue;
        };
        let mut names = HashSet::new();
        declared_prop_names(&Value::Object(params.clone()), &mut names);
        result.insert(name.to_string(), names);
    }
    result
}

type CacheEntry = (Vec<Value>, HashMap<String, HashSet<String>>);

fn sanitize_cache() -> &'static Mutex<Vec<(String, CacheEntry)>> {
    static CACHE: OnceLock<Mutex<Vec<(String, CacheEntry)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn cache_max() -> &'static Mutex<usize> {
    static MAX: OnceLock<Mutex<usize>> = OnceLock::new();
    MAX.get_or_init(|| Mutex::new(256))
}

/// Port of `configure_schema_cache` — bound the memo to the operator's size;
/// 0 disables it.
pub fn configure_schema_cache(max_entries: usize) {
    *cache_max().lock() = max_entries;
    let mut cache = sanitize_cache().lock();
    while cache.len() > max_entries {
        cache.remove(0);
    }
}

/// Canonical hash key: sorted-key JSON rendering.
fn cache_key(tools: &[Value]) -> String {
    // Sorted-key rendering: rebuild every object with sorted keys.
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                let mut out = Map::new();
                for k in keys {
                    out.insert(k.clone(), sorted(&o[k]));
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&sorted(&Value::Array(tools.to_vec()))).unwrap_or_default()
}

/// Port of `sanitize_and_declare` — `(sanitized_tools, declared_props)` with a
/// bounded memo.
pub fn sanitize_and_declare(tools: &[Value]) -> (Vec<Value>, HashMap<String, HashSet<String>>) {
    if tools.is_empty() {
        return (Vec::new(), HashMap::new());
    }
    let key = cache_key(tools);
    {
        let mut cache = sanitize_cache().lock();
        if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
            // LRU: move hit to the back (most recently used), matching
            // Python's `move_to_end(key)`; clone so callers get an owned copy.
            let entry = cache.remove(pos);
            let hit = entry.1.clone();
            cache.push(entry);
            return hit;
        }
    }
    let declared = declared_props(tools);
    let clean = sanitize_nim_tool_schemas(tools);
    if *cache_max().lock() > 0 {
        let mut cache = sanitize_cache().lock();
        cache.push((key, (clean.clone(), declared.clone())));
        let max = *cache_max().lock();
        while cache.len() > max {
            cache.remove(0);
        }
    }
    (clean, declared)
}

/// Port of `sanitize_nim_tool_schemas`.
pub fn sanitize_nim_tool_schemas(tools: &[Value]) -> Vec<Value> {
    let mut sanitized: Vec<Value> = Vec::new();
    for tool in tools {
        let Some(tool) = tool.as_object() else {
            sanitized.push(tool.clone());
            continue;
        };
        let mut out = tool.clone();
        if let Some(fn_) = tool.get("function").and_then(Value::as_object) {
            let mut out_fn = fn_.clone();
            if let Some(params) = fn_.get("parameters").and_then(Value::as_object) {
                let (_, clean) = sanitize_schema_node(&Value::Object(params.clone()));
                let clean = alias_unsafe_params(&clean);
                out_fn.insert("parameters".to_string(), clean);
            }
            out.insert("function".to_string(), Value::Object(out_fn));
        }
        sanitized.push(Value::Object(out));
    }
    sanitized
}

/// Port of `unalias_nim_tool_args` — map `_nim_arg_type` back to `type`,
/// recursively.
pub fn unalias_nim_tool_args(
    args: &Map<String, Value>,
    aliases: &HashMap<String, String>,
) -> Map<String, Value> {
    if aliases.is_empty() {
        return args.clone();
    }
    let mut out = Map::new();
    for (k, v) in args {
        let key = aliases.get(k).cloned().unwrap_or_else(|| k.clone());
        out.insert(key, unalias_value(v, aliases));
    }
    out
}

fn unalias_value(value: &Value, aliases: &HashMap<String, String>) -> Value {
    match value {
        Value::Object(o) => Value::Object(unalias_nim_tool_args(o, aliases)),
        Value::Array(a) => Value::Array(a.iter().map(|v| unalias_value(v, aliases)).collect()),
        other => other.clone(),
    }
}

/// Port of `_sanitize_schema_node` — `(keep, sanitized)`.
fn sanitize_schema_node(value: &Value) -> (bool, Value) {
    match value {
        Value::Bool(_) => (false, Value::Null),
        Value::Object(obj) => {
            let mut out = Map::new();
            for (key, item) in obj {
                if SCHEMA_VALUE_KEYS.contains(&key.as_str()) {
                    let (keep, clean) = sanitize_schema_node(item);
                    if keep {
                        out.insert(key.clone(), clean);
                    }
                } else if SCHEMA_LIST_KEYS.contains(&key.as_str()) {
                    if let Value::Array(items) = item {
                        let mut kept = Vec::new();
                        for sub in items {
                            let (keep, clean) = sanitize_schema_node(sub);
                            if keep {
                                kept.push(clean);
                            }
                        }
                        if !kept.is_empty() {
                            out.insert(key.clone(), Value::Array(kept));
                        }
                    } else {
                        out.insert(key.clone(), item.clone());
                    }
                } else if SCHEMA_MAP_KEYS.contains(&key.as_str()) {
                    if let Value::Object(m) = item {
                        let mut kept = Map::new();
                        for (mk, mv) in m {
                            let (keep, clean) = sanitize_schema_node(mv);
                            if keep {
                                kept.insert(mk.clone(), clean);
                            }
                        }
                        out.insert(key.clone(), Value::Object(kept));
                    } else {
                        out.insert(key.clone(), item.clone());
                    }
                } else {
                    out.insert(key.clone(), item.clone());
                }
            }
            (true, Value::Object(out))
        }
        Value::Array(items) => {
            let mut kept = Vec::new();
            for item in items {
                let (keep, clean) = sanitize_schema_node(item);
                if keep {
                    kept.push(clean);
                }
            }
            (true, Value::Array(kept))
        }
        other => (true, other.clone()),
    }
}

fn alias_unsafe_params(parameters: &Value) -> Value {
    alias_in_node(parameters)
}

/// Port of `_renames_for_node` — `{original: alias}` for one `properties` map.
fn renames_for_node(props: &Map<String, Value>) -> HashMap<String, String> {
    let mut moved: HashSet<String> = props
        .keys()
        .filter(|n| UNSAFE_PARAM_NAMES.contains(&n.as_str()))
        .cloned()
        .collect();
    loop {
        let occupied: HashSet<String> = moved
            .iter()
            .map(|n| format!("{ALIAS_PREFIX}{n}"))
            .filter(|alias| props.contains_key(alias))
            .collect();
        let fresh: HashSet<String> = occupied.difference(&moved).cloned().collect();
        if fresh.is_empty() {
            break;
        }
        moved.extend(fresh);
    }
    moved
        .into_iter()
        .map(|name| {
            let alias = format!("{ALIAS_PREFIX}{name}");
            (name, alias)
        })
        .collect()
}

/// Port of `_alias_in_node`.
fn alias_in_node(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(alias_in_node).collect()),
        Value::Object(obj) => {
            let mut local_aliases: HashMap<String, String> = HashMap::new();
            let mut out = Map::new();
            if let Some(Value::Object(props)) = obj.get("properties") {
                let renamed = renames_for_node(props);
                let mut aliased_props = Map::new();
                for (name, schema) in props {
                    let aliased = alias_in_node(schema);
                    let final_name = renamed.get(name).cloned().unwrap_or_else(|| name.clone());
                    if final_name != *name {
                        local_aliases.insert(name.clone(), final_name.clone());
                    }
                    aliased_props.insert(final_name, aliased);
                }
                out.insert("properties".to_string(), Value::Object(aliased_props));
            }
            for (key, item) in obj {
                if key == "properties" {
                    continue;
                }
                if key == "required" {
                    if let Value::Array(required) = item {
                        let mapped = required
                            .iter()
                            .map(|r| match r.as_str() {
                                Some(s) => json_string(
                                    local_aliases
                                        .get(s)
                                        .cloned()
                                        .unwrap_or_else(|| s.to_string()),
                                ),
                                None => r.clone(),
                            })
                            .collect();
                        out.insert(key.clone(), Value::Array(mapped));
                        continue;
                    }
                }
                out.insert(key.clone(), alias_in_node(item));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn json_string(s: String) -> Value {
    Value::String(s)
}

/// Port of `collect_nim_tool_aliases` — `{tool_name: {alias: original}}`.
pub fn collect_nim_tool_aliases(
    tools: &[Value],
    declared: Option<&HashMap<String, HashSet<String>>>,
) -> HashMap<String, HashMap<String, String>> {
    let mut result = HashMap::new();
    let empty = HashSet::new();
    for tool in tools {
        let Some(tool) = tool.as_object() else {
            continue;
        };
        let Some(fn_) = tool.get("function").and_then(Value::as_object) else {
            continue;
        };
        let Some(name) = fn_
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Some(params) = fn_.get("parameters").and_then(Value::as_object) else {
            continue;
        };
        let mut aliases: HashMap<String, String> = HashMap::new();
        let declared_names = declared.and_then(|d| d.get(name)).unwrap_or(&empty);
        collect_aliases_in_node(&Value::Object(params.clone()), &mut aliases, declared_names);
        if !aliases.is_empty() {
            result.insert(name.to_string(), aliases);
        }
    }
    result
}

fn collect_aliases_in_node(
    value: &Value,
    aliases: &mut HashMap<String, String>,
    declared: &HashSet<String>,
) {
    match value {
        Value::Array(items) => {
            for v in items {
                collect_aliases_in_node(v, aliases, declared);
            }
        }
        Value::Object(obj) => {
            if let Some(Value::Object(props)) = obj.get("properties") {
                for pname in props.keys() {
                    if declared.contains(pname) {
                        continue;
                    }
                    if let Some(original) = pname.strip_prefix(ALIAS_PREFIX) {
                        aliases.insert(pname.clone(), original.to_string());
                    }
                }
                for schema in props.values() {
                    collect_aliases_in_node(schema, aliases, declared);
                }
            }
            for key in [SCHEMA_VALUE_KEYS, SCHEMA_LIST_KEYS, SCHEMA_MAP_KEYS].concat() {
                if let Some(v) = obj.get(key) {
                    collect_aliases_in_node(v, aliases, declared);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn tool(name: &str, params: Value) -> Value {
        serde_json::json!({
            "type": "function",
            "function": {"name": name, "parameters": params}
        })
    }

    #[test]
    fn boolean_subschemas_are_stripped() {
        let v = obj(serde_json::json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {"a": {"type": "string"}, "b": false},
            "items": {"type": "object", "additionalProperties": false}
        }));
        let (_, clean) = sanitize_schema_node(&Value::Object(v));
        assert!(clean.get("additionalProperties").is_none());
        assert!(clean["properties"].get("b").is_none());
        assert!(clean["items"].get("additionalProperties").is_none());
        assert_eq!(
            clean["properties"]["a"]["type"],
            serde_json::json!("string")
        );
    }

    #[test]
    fn unsafe_param_names_are_aliased() {
        let v = obj(serde_json::json!({
            "type": "object",
            "properties": {"type": {"type": "string"}, "path": {"type": "string"}},
            "required": ["type", "path"]
        }));
        let out = alias_in_node(&Value::Object(v));
        assert!(out["properties"].get("_nim_arg_type").is_some());
        assert!(out["properties"].get("type").is_none());
        assert_eq!(
            out["required"],
            serde_json::json!(["_nim_arg_type", "path"])
        );
    }

    #[test]
    fn literal_alias_collision_propagates_outward() {
        // `type` + a literal `_nim_arg_type` both declared (AUDIT #201).
        let v = obj(serde_json::json!({
            "type": "object",
            "properties": {
                "type": {"type": "string"},
                "_nim_arg_type": {"type": "string"}
            }
        }));
        let out = alias_in_node(&Value::Object(v));
        let props = out["properties"].as_object().unwrap();
        assert!(props.contains_key("_nim_arg_type"));
        assert!(props.contains_key("_nim_arg__nim_arg_type"));
        assert_eq!(props.len(), 2);
    }

    #[test]
    fn nested_items_params_are_aliased_and_collected() {
        let tools = vec![tool(
            "Edit",
            serde_json::json!({
                "type": "object",
                "properties": {"edits": {"type": "array",
                    "items": {"type": "object",
                        "properties": {"type": {"type": "string"}}}}}
            }),
        )];
        let (clean, declared) = sanitize_and_declare(&tools);
        let aliases = collect_nim_tool_aliases(&clean, Some(&declared));
        let edit = aliases.get("Edit").expect("aliases for Edit");
        assert_eq!(edit.get("_nim_arg_type").map(String::as_str), Some("type"));
    }

    #[test]
    fn unalias_is_recursive() {
        let aliases: HashMap<String, String> = [("_nim_arg_type".to_string(), "type".to_string())]
            .into_iter()
            .collect();
        let args = obj(serde_json::json!({
            "_nim_arg_type": "x",
            "nested": {"_nim_arg_type": "y"},
            "list": [{"_nim_arg_type": "z"}]
        }));
        let out = unalias_nim_tool_args(&args, &aliases);
        assert_eq!(out["type"], serde_json::json!("x"));
        assert_eq!(out["nested"]["type"], serde_json::json!("y"));
        assert_eq!(out["list"][0]["type"], serde_json::json!("z"));
    }

    #[test]
    fn declared_alias_named_param_is_not_reversed() {
        // A caller literally declares `_nim_arg_foo` (AUDIT #251).
        let tools = vec![tool(
            "f",
            serde_json::json!({"type": "object",
                "properties": {"_nim_arg_foo": {"type": "string"}}}),
        )];
        let (clean, declared) = sanitize_and_declare(&tools);
        let aliases = collect_nim_tool_aliases(&clean, Some(&declared));
        assert!(!aliases.contains_key("f"), "{aliases:?}");
    }
}
