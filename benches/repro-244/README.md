# Reproduction kit for issue #244

This kit rebuilds the base side (`main`) and the two change sides (`pr1`, `pr2`) of the timing and fault-count
comparison in the pull requests for issue #244, checks that each build is what it claims to be, and then times the
builds with a fixed method. Everything runs through `compare.py`, a single Python script that uses only the standard
library.

## Contents

| File | What it is |
|---|---|
| `compare.py` | The four stages: `prepare`, `check`, `run` and `results`. Its opening comment gives the full usage. |
| `method.json` | The method: toolchain pin, kit file digests, frozen compiler flags, run settings and canonical results. |
| `fixtures.sha256` | The SHA-256 of every input text the timed programs parse. |
| `rust/` | The five Rust files `prepare` adds to each side's tree: `kit_time.rs`, `kit_faults.rs`, `kit_small.rs`, `kit_fixtures.rs` and `shapes.rs`. |
| `selftest/` | Two test-only patches, `plant-delay.patch` and `plant-alloc.patch`, that plant a known defect in a separate copy of a change side. |
| `commits.json` | The commits that `prepare --commits commits.json` builds, each pinned by its full commit id: the heads of the two pull requests (`pr1`, `pr2`) and the `main` commit they are based on. |
| `claims.tsv` | One row per headline figure in the pull request descriptions: the body phrase, shape, size, entry, mode, statistic, sides, `value_side` (whose value the row holds), the published value and the `compare.py` command that gives it. 59 of its 87 values stand in no table of this folder; they come from the same headline run. |
| `rows.headline.tsv` | The headline run's rows, one per line: mode, shape, size and the sides it runs on. `run --rows headline` reads it. |
| `results.headline.md` | The headline run's full results table for the second pull request: each row's `main` value, its value, the middle one of the three invocations' ratios (so it can differ from one shown value divided by the other), and whether `main`'s three process values were within 5% in each invocation. |

## Stages

- `prepare` checks the inputs, makes one source tree per side from `git archive`, adds the kit's Rust files, builds
  every kit program, checks the compiler flags each unit was built with and the fixture texts, and writes
  `prepare.json`. It times nothing.
- `check` checks a prepared folder again: every side tree and every built program against `prepare`'s record.
- `run` runs `check`, then times the programs on the rows of a rows file and writes `run.json`, `raw.csv` and
  `tables.md`.
- `results` runs `check`, then runs each timing row once, untimed, and compares its canonical result with
  `method.json`'s.

## Headline run

- The headline run is one `run` of all rows of `rows.headline.tsv` (44 timing rows, the nine small-call figures and
  44 fault rows) on the commits of `commits.json`, made on 2026-12-26 (UTC): 1,551 processes, none stopped. Every
  headline figure in the two pull request descriptions comes from it, and `results.headline.md` holds its full table
  for the second pull request.
- The same programs, equal by SHA-256, had run the same rows once before on that machine, on 2026-12-26 (UTC), and a
  shorter run of some of the rows came before both. The shorter run had bands, fixed before it from a run of earlier
  commits on the same kind of machine; 56 of its 78 ratios to `main` lay outside them (36 above, 20 below), and
  upstream's `main` had changed in between (release 0.6.0, and other versions of four crates in the programs' build:
  `libc`, `chrono`, `itertools` and `autocfg`). Over the 96 ratios to `main`, the two full runs lie 0.4% apart in
  the median and 6.0% at most (`code2nokw 1000`, `pr1`). No ratio is at or below 1.05 in one run and above it in the
  other. No figure is taken from the two earlier runs.
- Expect differences of that size when you repeat the run on one machine, and larger ones on another machine (see
  "Host dependence").
- The figures are times of a call. The release of the result is timed apart; when it is added, `fieldnullref`
  300,000 (both pull requests) and `fieldnullref` 1,000,000 (the second) go from at or below 1.05 times `main` to
  above it.

## Glossary

- **Process**: one launch of a kit program for one row on one side. A timing process makes 7 calls, a small-call
  process takes 7 samples of each call it times, and a fault process makes 30 calls.
- **Process value**: a process's figure for its row. For timing and small calls it is the median of its 7 samples
  (the 4th of the 7 in sorted order). For faults it is the mean count of minor page faults over calls 2 to 30.
- **Round**: one pass over a part's rows, in which each row runs one process on each of its sides. The sides' order
  changes from round to round; with three sides, each goes first once in every invocation.
- **Invocation**: one load wait, then three rounds of the timing rows, then three rounds of the small calls. A row's
  invocation value is the median of its three process values, and its ratio is a change side's invocation value
  over `main`'s. The headline run made three invocations. Fault rows belong to no invocation: they run once, after
  the last invocation, in three rounds of their own.
- **Quiet**: an invocation is quiet for a row when `main`'s three process values are within 5% (the largest at most
  1.05 times the smallest). The tables mark each invocation `Q` or `NQ`. A row without `main` has no mark.
- **Load wait**: before each invocation, while the one-minute load average is above 8, `run` waits and reads it
  again every 2 minutes, for at most 10 minutes, then runs and records the load. It also reads and prints the load
  at every process launch.
- **Entry**: the SDK call a row times. Timing rows time `ToolDescription::validate_input(&input, HashMap::new())`,
  fault rows `ServerDescription::validate_input(&input)`, and the small calls time schema loading
  (`ToolDescription::from_json_str`), validation, and parsing then validation. Each row of `claims.tsv` names its
  entry.
- **Shapes**: a shape is a tool schema and an argument of size n, which `kit_fixtures` writes from `shapes.rs`. For
  the array shapes n is the item count, for `wideobj` the member count, and for `code5`, `code2typed` and
  `code2nokw` the depth.
  - `unionint`: n integers, each item checked against `anyOf` null or integer.
  - `typeint`: n integers against `"type": ["integer", "null"]`.
  - `refint`: n integers through a `$ref` to an integer definition.
  - `unionobj1`: n objects of one integer member against `anyOf` null or an object that declares that member.
  - `numunion`: n copies of `1.5` against `anyOf` integer or number.
  - `nullrefarr`: an array that may be null (`anyOf` null or array) of n integers through a `$ref`.
  - `refobj10`: n objects of 10 integer members through a `$ref` to an object that declares the 10.
  - `objref`: the same schema and argument as `refobj10`.
  - `objinline`, `objinline-<c>`: n objects of c integer members (10 unless the name gives c) against an inline
    object that declares the c.
  - `objunion`: n objects of 10 integer members against `anyOf` null or that object.
  - `widearr`: n integers through a `$ref` to a definition inside `inputSchema`.
  - `wideplain`: n integers against a plain integer item schema inside `inputSchema`.
  - `wideobj`: one object of n string members against `additionalProperties` of type string.
  - `nullrefint`: n integers against `anyOf` a `$ref` to an integer, or null.
  - `nullrefobj`: n objects of one integer member against `anyOf` a `$ref` to an object that declares it, or null.
  - `refobj`: n objects of one integer member through a `$ref` to an object that declares it.
  - `inlinenullobj`: n objects of one integer member against `anyOf` that object written inline, or null.
  - `fieldnullref`: n objects whose one member `m` is checked against `anyOf` a `$ref` to an object of one integer
    member, or null.
  - `strorref`: n objects of one integer member against `anyOf` string, or a `$ref` to an object that declares it.
  - `taggedref`: n objects of one integer member against `oneOf` two object `$ref`s: one declares the integer
    member, and the other requires a string member `k1`.
  - `code5`: a value nested n deep through one recursive definition whose `anyOf` tries a closed two-item tuple, an
    array and a string.
  - `code2typed`: objects nested n deep through a recursive `Node` definition, an `anyOf` of two object forms whose
    `kind` member is an integer in one and a string in the other.
  - `code2nokw`: as `code2typed`, with `kind` a string in both forms.
  - The small calls' three inputs: `one-int` (one integer), `three-scalars` (an integer, a string and a boolean)
    and `schemars-like` (five parameters as the schemars crate writes them: a string, a `$ref`, a nullable `$ref`,
    a `$ref` to a string enum and a nullable integer).

## Host dependence

- Each figure compares `main` with a change side on one machine, from one `run`, which records that machine's host
  line: its CPU model, online CPUs, CPU affinity, kernel, distribution and C library.
- Absolute times are host-specific. The figures to compare are the ratios within one run.
- Large-array times and fault counts depend on the host's C library allocator and kernel, so a row can read
  differently on another machine, even in direction.
- The predictions and their bands come from a calibration on an AMD EPYC 7R13 host, with an earlier `main` and
  earlier commits of the two pull requests. The headline run was made on another machine and is not judged against
  them.

## Platform

- Fault mode is supported only on Linux x86-64 with glibc. It reads the calling thread's minor-fault counter from
  `/proc/thread-self/stat`.
- `compare.py` needs Python 3.8 or later and its standard library only, since its configuration files are JSON. One
  check needs Python 3.11: reading a side's `rust/Cargo.toml` that differs from the base side's, which `compare.py`
  refuses on an older Python.

## Known limits

- `prepare` sets `GIT_NO_LAZY_FETCH=1`, so that git does not fetch a missing object from a promisor remote while it
  reads a side's commit. Git honours that variable from version 2.45. With an older git and a partial (blobless)
  clone, git can still fetch missing objects during `prepare`. Whatever git returns, `prepare` hashes the commit
  object, every tree object and every archived file and compares each with the id the pinned commit names, so a
  fetched object cannot change a side's tree unnoticed. Still, use a full clone or git 2.45 or later.
- When a commit's tree names one path twice, `prepare` stops with an internal error while it unpacks the archive,
  before its own tree check can refuse the commit with a named reason. It still stops, and nothing is built.
- When a commit's tree is empty, `prepare` stops with an internal error (a `tarfile` read error) while it unpacks
  the archive, not with a named refusal. It still stops, and nothing is built.
- `prepare`'s walk of a commit's tree checks each entry's name, rejects a name that appears twice, and checks each
  object's kind. No test case reaches these three checks.
- The runs behind the pull request descriptions also used an offline check before each build session. It is not
  part of the kit. It confirms that cargo resolves crates only from a local vendored directory, and that without
  those settings cargo would try a fetch. Two limits of that check:
  - Its `--toolchain` option and its toolchain name check have no test case.
  - It accepts fewer toolchain names than `prepare` does. A name it does not accept stops it, so it never passes a
    toolchain it cannot check.
- `pr1` and `pr2` are the heads of the two pull requests at the time this kit was added. If a pull request gets new
  commits later, the kit still builds the pinned ones, because those are what the headline run measured. If your
  clone lacks a pinned commit, fetch it by its full commit id, or fetch the pull request's branch while that commit
  is still on it.
- The programs' SHA-256 values depend on where the crates' sources lie, because the compiler writes their paths into
  the programs. Built from another place, the values differ; `prepare` records them in `prepare.json` and compares
  them with no published value.
