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

// Timing driver of the reproduction kit. It uses the SDK's public API only, so the
// same source builds on `main` and on both pull requests.
//
// Usage:
//   kit_time vtime <shape> <n> <runs>  time validate_input alone <runs> times; the result is dropped
//                                      after the clock stops (drop timed separately); then the
//                                      canonical text of one more result is hashed
//   kit_time vmem <shape> <n> <runs>   minor page faults and peak resident set per validation
//   kit_time batch <list> <out>        validate every case of <list> (lines "<id> <tool> <args>")
//                                      and write "<id>\t<canonical outcome>" lines to <out>
use std::io::Write;
use std::time::Instant;

include!("kit/shapes.rs");

fn load(shape: &str, n: usize) -> (ToolDescription, Input) {
    let (tool, arg) = time_shape(shape, n);
    (ToolDescription::from_json_str(&tool).unwrap(), Input::from_json_str(&call(&arg)).unwrap())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args[1].as_str() {
        "vtime" => {
            let (name, n, runs) =
                (args[2].clone(), args[3].parse::<usize>().unwrap(), args[4].parse::<usize>().unwrap());
            // A 256 MiB thread, so a 4 GiB address-space limit leaves room for 1,000,000-item
            // object arrays; the deepest timed shape needs far less.
            on_thread(1 << 28, move || {
                let (tool, input) = load(&name, n);
                let mut times = Vec::new();
                let mut drops = Vec::new();
                for _ in 0..runs {
                    let start = Instant::now();
                    let r = tool.validate_input(&input, HashMap::new());
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    let start = Instant::now();
                    drop(r);
                    drops.push(start.elapsed().as_secs_f64() * 1000.0);
                    times.push(elapsed);
                }
                let r = tool.validate_input(&input, HashMap::new());
                let canon = canon_result(&r);
                say(format!(
                    "VTIME {name} {n} median_ms {:.3} drop_ms {:.3} canon_len {} canon_fnv {:016x} head {}",
                    median(times),
                    median(drops),
                    canon.len(),
                    fnv(&canon),
                    canon.chars().take(40).collect::<String>()
                ));
            });
        }
        "vmem" => {
            let (name, n, runs) =
                (args[2].clone(), args[3].parse::<usize>().unwrap(), args[4].parse::<usize>().unwrap());
            on_thread(1 << 30, move || {
                let (tool, input) = load(&name, n);
                let (rss_loaded, _) = rss_kib();
                // Per validation: minor faults during the call, during dropping its result, the
                // peak resident set during the call, and the resident set after the drop.
                let mut rows = Vec::new();
                for _ in 0..runs {
                    reset_peak();
                    let f0 = minor_faults();
                    let r = tool.validate_input(&input, HashMap::new());
                    let f1 = minor_faults();
                    let (_, peak) = rss_kib();
                    drop(r);
                    let f2 = minor_faults();
                    let (rss2, _) = rss_kib();
                    rows.push((f1 - f0, f2 - f1, peak, rss2));
                }
                let rest = |pick: fn(&(u64, u64, u64, u64)) -> u64| {
                    median(rows[1..].iter().map(|r| pick(r) as f64).collect())
                };
                say(format!(
                    "VMEM {name} {n} rss_loaded_kib {rss_loaded} first_faults {} first_drop_faults {} first_peak_kib {} first_after_kib {} rest_faults {:.0} rest_drop_faults {:.0} rest_peak_kib {:.0} rest_after_kib {:.0} total_faults {}",
                    rows[0].0,
                    rows[0].1,
                    rows[0].2,
                    rows[0].3,
                    rest(|r| r.0),
                    rest(|r| r.1),
                    rest(|r| r.2),
                    rest(|r| r.3),
                    rows.iter().map(|r| r.0 + r.1).sum::<u64>()
                ));
            });
        }
        "batch" => {
            let (list, out) = (args[2].clone(), args[3].clone());
            on_thread(256 << 20, move || {
                let list = std::fs::read_to_string(&list).unwrap();
                let mut out = std::io::BufWriter::new(std::fs::File::create(&out).unwrap());
                for line in list.lines() {
                    let mut parts = line.split(' ');
                    let (id, tool, arg) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
                    let tool_text = std::fs::read_to_string(tool).unwrap();
                    let arg_text = std::fs::read_to_string(arg).unwrap();
                    let text = match ToolDescription::from_json_str(&tool_text) {
                        Err(_) => "load error".to_string(),
                        Ok(tool) => {
                            let input = Input::from_json_str(&format!(
                                r#"{{"params": {{"name": "t", "arguments": {}}}}}"#,
                                arg_text.trim()
                            ))
                            .unwrap();
                            canon_result(&tool.validate_input(&input, HashMap::new()))
                        }
                    };
                    writeln!(out, "{id}\t{text}").unwrap();
                }
                out.flush().unwrap();
                say("BATCH done".to_string());
            });
        }
        other => panic!("unknown command {other}"),
    }
}
