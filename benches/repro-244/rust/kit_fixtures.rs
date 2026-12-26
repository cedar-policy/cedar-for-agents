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

// Writes every text the kit's modes parse, one file per text, so that their SHA-256 digests can be
// checked against `kit/fixtures.sha256`. Usage: `kit_fixtures <rows.tsv> <out dir>`.
//
// Each line of `rows.tsv` is `<kind>\t<shape>\t<n>`:
// - `time`: the timing tool text and spaced call text, `<out>/time/<shape>-<n>.tool.json` and
//   `.call.json`, from `time_shape` and `call`;
// - `fault`: the fault mode's unspaced call text, `<out>/fault/<shape>-<n>.call.json`, built from
//   `time_shape`'s argument the way the fault mode builds it (its tool text is the timing tool text);
// - `small`: the small-call schema text and raw call text, `<out>/small/<shape>.tool.json` and
//   `.call.json`, from the small-call test's `shape`, with `n` written as `0`.
// Files hold the exact text bytes, with no added newline. Nothing large is parsed or validated:
// the only parsing is inside the small-call `shape`, on its three small inputs.
use std::path::Path;

include!("kit/shapes.rs");

#[allow(unused_imports)]
mod small {
    include!("../tests/kit_small.rs");

    /// The schema text and the raw call text of one small-call input.
    pub(super) fn texts(name: &str) -> (String, String) {
        let (_tool, _input, raw, text) = shape(name);
        (text, raw)
    }
}

/// The small-call inputs `shape` knows by name (any other name would fall through to the last one).
const SMALL_NAMES: [&str; 3] = ["one-int", "three-scalars", "schemars-like"];

fn write_text(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    assert!(!path.exists(), "refusing to overwrite {}", path.display());
    std::fs::write(&path, text.as_bytes()).unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert!(args.len() == 3, "usage: kit_fixtures <rows.tsv> <out dir>");
    let rows = std::fs::read_to_string(&args[1]).unwrap_or_else(|e| panic!("cannot read {}: {e}", args[1]));
    let out = Path::new(&args[2]);
    let (time_dir, fault_dir, small_dir) = (out.join("time"), out.join("fault"), out.join("small"));
    for dir in [&time_dir, &fault_dir, &small_dir] {
        std::fs::create_dir_all(dir).unwrap_or_else(|e| panic!("cannot create {}: {e}", dir.display()));
    }
    let mut written = 0usize;
    for (index, line) in rows.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        assert!(fields.len() == 3, "row {}: expected 3 tab-separated fields: {line:?}", index + 1);
        let (kind, shape, n) = (fields[0], fields[1], fields[2]);
        let n: usize = n.parse().unwrap_or_else(|e| panic!("row {}: bad size {n:?}: {e}", index + 1));
        match kind {
            "time" => {
                let (tool, arg) = time_shape(shape, n);
                write_text(&time_dir, &format!("{shape}-{n}.tool.json"), &tool);
                write_text(&time_dir, &format!("{shape}-{n}.call.json"), &call(&arg));
                written += 2;
            }
            "fault" => {
                let (_tool, arg) = time_shape(shape, n);
                let members = format!("\"p\":{arg}");
                let text = format!(r#"{{"params":{{"name":"t","arguments":{{{members}}}}}}}"#);
                write_text(&fault_dir, &format!("{shape}-{n}.call.json"), &text);
                written += 1;
            }
            "small" => {
                assert!(n == 0, "row {}: small rows carry n = 0", index + 1);
                assert!(SMALL_NAMES.contains(&shape), "row {}: unknown small-call input {shape:?}", index + 1);
                let (tool, call_text) = small::texts(shape);
                write_text(&small_dir, &format!("{shape}.tool.json"), &tool);
                write_text(&small_dir, &format!("{shape}.call.json"), &call_text);
                written += 2;
            }
            other => panic!("row {}: unknown row kind {other:?}", index + 1),
        }
    }
    println!("kit_fixtures wrote {written} files");
}
