/*
 * Copyright Cedar Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

// Per-call time of small tool calls, the usual MCP case.
use mcp_tools_sdk::data::Input;
use mcp_tools_sdk::description::ToolDescription;
use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;

fn shape(name: &str) -> (ToolDescription, Input, String, String) {
    let (defs, props, args) = match name {
        "one-int" => ("{}", r#"{"n": {"type": "integer"}}"#, r#"{"n": 5}"#),
        "three-scalars" => (
            "{}",
            r#"{"a": {"type": "integer"}, "b": {"type": "string"}, "c": {"type": "boolean"}}"#,
            r#"{"a": 1, "b": "x", "c": true}"#,
        ),
        _ => (
            r##"{"Item": {"type": "object", "properties": {"id": {"type": "integer"}, "name": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}, "required": ["id"]}, "Mode": {"type": "string", "enum": ["fast", "slow"]}}"##,
            r##"{"q": {"type": "string"}, "item": {"$ref": "#/$defs/Item"}, "maybe": {"anyOf": [{"$ref": "#/$defs/Item"}, {"type": "null"}]}, "mode": {"$ref": "#/$defs/Mode"}, "n": {"type": ["integer", "null"]}}"##,
            r#"{"q": "hello", "item": {"id": 1, "name": "a", "tags": ["x", "y"]}, "maybe": null, "mode": "fast", "n": 3}"#,
        ),
    };
    let text = format!(
        r##"{{"name": "t", "$defs": {defs}, "inputSchema": {{"type": "object", "properties": {props}}}}}"##
    );
    let tool = ToolDescription::from_json_str(&text).unwrap();
    let raw = format!(r##"{{"params": {{"name": "t", "arguments": {args}}}}}"##);
    let input = Input::from_json_str(&raw).unwrap();
    (tool, input, raw, text)
}

#[test]
fn kit_small_print() {
    let calls = 100_000;
    for name in ["one-int", "three-scalars", "schemars-like"] {
        let (tool, input, raw, schema_text) = shape(name);
        assert!(tool.validate_input(&input, HashMap::new()).is_ok());
        let mut load_samples = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            for _ in 0..10_000 { black_box(ToolDescription::from_json_str(black_box(&schema_text)).unwrap()); }
            load_samples.push(start.elapsed().as_nanos() as f64 / 10_000.0);
        }
        println!("RAW {name} schema-load {:?}", load_samples);
        let mut rounds = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            for _ in 0..calls {
                black_box(tool.validate_input(black_box(&input), HashMap::new()).is_ok());
            }
            rounds.push(start.elapsed().as_nanos() as f64 / calls as f64);
        }
        println!("RAW {name} validate {:?}", rounds);
        rounds.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("SMALL {name}: median {:.1} ns/call (min {:.1}, max {:.1})", rounds[3], rounds[0], rounds[6]);
        let mut rounds = Vec::new();
        for _ in 0..7 {
            let start = Instant::now();
            for _ in 0..calls {
                let parsed = Input::from_json_str(black_box(&raw)).unwrap();
                black_box(tool.validate_input(&parsed, HashMap::new()).is_ok());
            }
            rounds.push(start.elapsed().as_nanos() as f64 / calls as f64);
        }
        println!("RAW {name} parse+validate {:?}", rounds);
        rounds.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("SMALL {name} parse+validate: median {:.1} ns/call (min {:.1}, max {:.1})", rounds[3], rounds[0], rounds[6]);
    }
}
