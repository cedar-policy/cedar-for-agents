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

//! Fault-count driver of the reproduction kit: the server entry, one call window per validation.
mod fixtures {
use mcp_tools_sdk::data::{Input, Output};
use mcp_tools_sdk::description::{Parameters, ServerDescription, ToolDescription};
use std::collections::HashMap;

mod old {
    include!("kit/shapes.rs");
    pub(super) fn shape(name: &str, n: usize) -> (String, String) { time_shape(name, n) }
    pub(super) fn array(n: usize) -> String { repeat_array("1", n) }
}

pub enum Entry {
    Server(ServerDescription),
    Direct(ToolDescription),
}
pub enum Request {
    Input(Input),
    Output(Output),
}
pub struct Fixture {
    pub entry: Entry,
    pub request: Request,
    pub server_defs: usize,
}

fn multi(name: &str, n: usize) -> (String, String) {
    let (count, last) = match name {
        "multi-1" => (1, false),
        "multi-2-first" | "multi-repeat" | "multi-invalid" => (2, false),
        "multi-2-last" => (2, true),
        "multi-3-first" => (3, false),
        "multi-3-last" => (3, true),
        "multi-5-first" => (5, false),
        "multi-5-last" => (5, true),
        _ => panic!("unknown multi-key row {name}"),
    };
    let mut names = vec!["p".to_owned()];
    names.extend((1..count).map(|i| format!("k{i}")));
    if last { names.rotate_left(1); }
    let mut props = Vec::new();
    for key in &names {
        let ty = if key == "p" {
            r#"{"type":"array","items":{"anyOf":[{"type":"null"},{"type":"integer"}]}}"#
        } else {
            r#"{"type":"integer"}"#
        };
        props.push(format!("\"{key}\":{ty}"));
    }
    let required = names.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(",");
    let schema = format!(r#"{{"name":"t","$defs":{{}},"inputSchema":{{"type":"object","properties":{{{}}},"required":[{required}]}}}}"#, props.join(","));
    let mut fields = vec![format!("\"p\":{}", old::array(n))];
    for i in 1..count {
        let val = if name == "multi-invalid" { "\"bad\"" } else { "1" };
        fields.push(format!("\"k{i}\":{val}"));
    }
    (schema, fields.join(","))
}

pub fn make(name: &str, n: usize, output: bool, direct: bool) -> Fixture {
    let mut definitions = String::new();
    let (schema, members) = if let Some(count) = name.strip_prefix("serverdefs-") {
        let count: usize = count.parse().expect("server definition count");
        assert!([0, 1, 256].contains(&count));
        definitions = (0..count).map(|i| format!(r#""D{i}":{{"type":"integer"}}"#))
                                .collect::<Vec<_>>().join(",");
        let property = if count == 0 { r#"{"type":"integer"}"# } else { r##"{"$ref":"#/$defs/D0"}"## };
        let schema = format!(r#"{{"name":"t","inputSchema":{{"type":"object","properties":{{"p":{property}}},"required":["p"]}}}}"#);
        (schema, "\"p\":1".into())
    } else if matches!(name, "taggedref-layered" | "taggedref-layered-alternating") {
        assert!(!direct && n > 0);
        let (tool, original_input) = old::shape("taggedref", n);
        let p = r#""P": {"type": "object", "properties": {"k1": {"type": "string"}}, "required": ["k1"]}"#;
        let removed = format!(", {p}");
        assert_eq!(tool.matches(&removed).count(), 1);
        definitions = p.into();
        let mut tool = tool;
        let start = tool.find(&removed).unwrap();
        tool.replace_range(start..start+removed.len(), "");
        let input = if name == "taggedref-layered" {
            original_input
        } else {
            let items = (0..n).map(|i| if i % 2 == 0 {r#"{"k0": 1}"#} else {r#"{"k1": "p"}"#})
                .collect::<Vec<_>>().join(",");
            format!("[{items}]")
        };
        (tool, format!("\"p\":{input}"))
    } else if name == "scope-collision" {
        definitions = r#""T":{"type":"boolean"}"#.into();
        (r##"{"name":"t","$defs":{"T":{"type":"string"}},"inputSchema":{"type":"object","$defs":{"T":{"type":"integer"}},"properties":{"p":{"$ref":"#/$defs/T"}},"required":["p"]}}"##.into(),
         "\"p\":1".into())
    } else if name.starts_with("multi-") {
        multi(name, n)
    } else {
        let (schema, arg) = old::shape(name, n);
        (schema, format!("\"p\":{arg}"))
    };
    let schema = if output {
        schema.replacen("\"inputSchema\"", r#""inputSchema":{"type":"object","properties":{}},"outputSchema""#, 1)
    } else { schema };
    let request = if output {
        Request::Output(Output::from_json_str(&format!(r#"{{"result":{{"structuredContent":{{{members}}}}}}}"#)).unwrap())
    } else {
        Request::Input(Input::from_json_str(&format!(r#"{{"params":{{"name":"t","arguments":{{{members}}}}}}}"#)).unwrap())
    };
    let mut tool = ToolDescription::from_json_str(&schema).unwrap();
    if name == "multi-repeat" {
        let params = if output { tool.outputs() } else { tool.inputs() };
        let mut props = params.properties().cloned().collect::<Vec<_>>();
        props.push(props[1].clone());
        let repeated = Parameters::new(props, HashMap::new());
        let (input, out) = if output { (tool.inputs().clone(), repeated) } else { (repeated, tool.outputs().clone()) };
        tool = ToolDescription::new("t".into(), input, out, HashMap::new(), None);
    }
    let defs = if definitions.is_empty() {
        HashMap::new()
    } else {
        assert!(!direct, "populated-server fixtures are server-only");
        let list = format!(r#"{{"result":{{"tools":[],"$defs":{{{definitions}}}}}}}"#);
        let server = ServerDescription::from_json_str(&list).unwrap();
        server.type_definitions().map(|d| (d.name().into(), d.clone())).collect()
    };
    let server_defs = defs.len();
    let entry = if direct { Entry::Direct(tool) } else { Entry::Server(ServerDescription::new(std::iter::once(tool), defs)) };
    Fixture { entry, request, server_defs }
}
}
mod current {
use mcp_tools_sdk::data::{TypedInput, TypedOutput};
use mcp_tools_sdk::err::ValidationError;
use crate::fixtures::{Entry, Fixture, Request};

#[allow(dead_code)]
pub enum Outcome {
    Input(Result<TypedInput, ValidationError>),
    Output(Result<TypedOutput, ValidationError>),
}

pub fn ordinary(fixture: &Fixture) -> Outcome {
    match (&fixture.entry, &fixture.request) {
        (Entry::Server(s), Request::Input(i)) => Outcome::Input(s.validate_input(i)),
        (Entry::Server(s), Request::Output(o)) => Outcome::Output(s.validate_output("t", o)),
        (Entry::Direct(t), Request::Input(i)) => Outcome::Input(t.validate_input(i, Default::default())),
        (Entry::Direct(t), Request::Output(o)) => Outcome::Output(t.validate_output(o, Default::default())),
    }
}

}
mod worker_faults {
    // Minor page faults of the calling thread: field 10 (`minflt`) of `/proc/thread-self/stat`, the
    // counter that `getrusage(RUSAGE_THREAD)` reports. The reader allocates nothing: the path's C string
    // and the file's bytes stay on the stack.
    use std::io::Read;

    pub fn snapshot() -> i64 {
        let mut file = std::fs::File::open("/proc/thread-self/stat").unwrap();
        let mut buf = [0_u8; 1024];
        let mut len = 0;
        loop {
            assert!(len < buf.len(), "/proc/thread-self/stat does not fit in 1,024 bytes");
            let read = file.read(&mut buf[len..]).unwrap();
            len += read;
            if read == 0 || buf[len - 1] == b'\n' {
                break;
            }
        }
        // The command name can hold spaces or `)`, so the fields are counted after the last `)`:
        // the 8th token there is field 10.
        let close = buf[..len].iter().rposition(|&b| b == b')').expect("no `)` in /proc/thread-self/stat");
        let minflt = buf[close + 1..len]
            .split(u8::is_ascii_whitespace)
            .filter(|token| !token.is_empty())
            .nth(7)
            .expect("no field 10 in /proc/thread-self/stat");
        std::str::from_utf8(minflt).ok().and_then(|text| text.parse().ok()).expect("field 10 is not a decimal integer")
    }

    // One snapshot, then two back to back, which must agree. The kernel reads the counter before it
    // copies the bytes, so a fresh stack page that the first read touches would otherwise land in the
    // next reading.
    pub fn warm_up() {
        snapshot();
        let first = snapshot();
        let second = snapshot();
        assert_eq!(first, second, "the fault counter moved between two back-to-back snapshots");
    }
}
use std::{hint::black_box, time::Instant};

#[derive(Clone, Copy, Default)]
struct Sample {
    validate_ns: u64,
    cleanup_ns: u64,
    lifecycle_ns: u64,
    faults: i64,
}

fn nanos(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.duration_since(start).as_nanos()).unwrap()
}

fn worker(args: &[String]) {
    let [mode, entry, side, shape, size, n] = args else { panic!("MODE ENTRY SIDE SHAPE SIZE N") };
    let n: usize = n.parse().unwrap();
    assert!((1..=30).contains(&n));
    let timed = matches!(mode.as_str(), "time" | "faults");
    let checking = matches!(mode.as_str(), "canon" | "canon-full");
    let tracing = mode == "trace";
    assert!(timed || checking || tracing || mode == "exercise");
    let scratch_entry = matches!(entry.as_str(), "scratch-drop" | "scratch-recycle");
    assert!(scratch_entry || entry == "server" || entry == "direct");
    assert!(side == "input" || side == "output");
    let f = fixtures::make(shape, size.parse().unwrap(), side == "output", entry == "direct");
    let mut samples = [Sample::default(); 30];
    // All thirty slots exist and are touched whatever the call count.
    black_box(&mut samples);
    let clock = || timed.then(Instant::now);
    let init = clock();
    let initialized = clock();
    let mut validations = 0;
    let mut cleanups = 0;
    if mode == "faults" { worker_faults::warm_up(); }
    for (_i, sample) in samples.iter_mut().take(n).enumerate() {
        let f0 = (mode == "faults").then(worker_faults::snapshot);
        let start = clock();
        let result = current::ordinary(&f);
        // An opaque read keeps the owned result available before its consuming operation.
        let result = black_box(result);
        let validated = clock();
        validations += 1;
        drop(result);
        let finished = clock();
        let f1 = (mode == "faults").then(worker_faults::snapshot);
        cleanups += 1;
        if let (Some(a), Some(b), Some(c)) = (start, validated, finished) {
            sample.validate_ns = nanos(a, b);
            sample.cleanup_ns = nanos(b, c);
            sample.lifecycle_ns = nanos(a, c);
        }
        if let (Some(a), Some(b)) = (f0, f1) { sample.faults = b - a; }
    }
    let teardown = clock();
    let destroyed = clock();
    assert_eq!((validations, cleanups), (n, n));
    eprintln!("validations={validations} cleanups={cleanups} server_defs={} slots={}", f.server_defs, samples.len());
    if let (Some(a), Some(b), Some(c), Some(d)) = (init, initialized, teardown, destroyed) {
        println!("init_ns={} teardown_ns={}", nanos(a, b), nanos(c, d));
        for (i, s) in samples.iter().take(n).enumerate() {
            println!("call={} validate_ns={} cleanup_ns={} lifecycle_ns={} worker_fault_delta={}",
                     i+1, s.validate_ns, s.cleanup_ns, s.lifecycle_ns, s.faults);
        }
    }
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    std::thread::Builder::new().stack_size(256 << 20).spawn(move || worker(&args)).unwrap().join().unwrap();
}
