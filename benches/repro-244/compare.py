#!/usr/bin/env python3
# Copyright Cedar Contributors
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Build both sides of a comparison, check them, then time them.

Stages:
  prepare  checks the inputs, makes one source tree per side from `git archive`, adds the kit's five Rust files,
           builds every kit program, checks the compiler flags each unit was built with, checks the fixture texts
           and writes <work>/prepare.json. It times nothing.
  check    re-checks a prepared work folder: every side tree and every built program against prepare's record; then
           prints the host line it reads now (host_line_json: <object>) and every field that differs from prepare's.
  run      runs check, then times the programs prepare built with the Method (method.json "run") on the rows of a
           rows file, and writes <work>/runs/<UTC stamp>-<label>/ with run.json, raw.csv and tables.md. Every timing
           process's canonical result is compared with method.json's "canonical"; a difference stops that row. It
           reads the host line before the first launch, after every round of every part, after the last launch, and
           once more when it stops early, and records each read in run.json (host_line_reads).
  results  runs check, then Identity check 3: one untimed `kit_time vtime <shape> <n> 1` process per timing row and
           side, compared with method.json's "canonical"; writes <work>/results/<UTC stamp>/results.json and
           results.md.

Usage:
  compare.py prepare --commits <commits.json> --repo <git repo> --work <folder>
                     [--toolchain <name>] [--locked] [--freeze-lines]
                     [--plant <delay|alloc>] [--any-toolchain] [--base <sha>]
  compare.py check --work <folder>
  compare.py run --work <prepared folder> --rows <rows file | headline> --label <name> [--start <k>]
                 [--invocations <n> | --quick] [--parts timing,small,fault] [--pin-cpus <list>] [--no-aslr]
                 [--predictions <file>]
  compare.py results --work <prepared folder> [--rows <rows file | headline>]

Rows file: one row per line, `<part>\\t<shape>\\t<n>\\t<sides>`, part timing, small or fault, sides a comma-separated
subset of main,pr1,pr2 in that order with at least two members. `--rows headline` means the kit's rows.headline.tsv
and is refused while that file does not exist. `results` takes timing rows only; without --rows it runs every timing
fixture row of method.json on every side prepare built (main left out where main is exponential).

Deviations, each marked on every output line: --pin-cpus (CPU pinning), --no-aslr (each child gets the
ADDR_NO_RANDOMIZE personality before exec), --invocations above the published three (more invocations) and --quick
(one invocation; refused together with --invocations).

Self-test and off-pin folders: prepare --plant <name> builds a separate planted folder; it applies the patch that
method.json "selftest" names and pins to each PR side, never to main. run and results mark every line they write from
such a folder "planted <name>", and run refuses rows the plant does not list. prepare --any-toolchain builds anyway
when the toolchain or the frozen lines differ from method.json (both are printed and kept in prepare.json), and
prepare --base <sha> replaces main's commit with a full commit SHA the repository holds; run and results mark every
line they write from either kind of folder "off-pin". --freeze-lines is refused with any of the three.

prepare --locked maps each side's built unit hashes to the frozen ones before it compares the lines, and records each
side's map size in prepare.json (hash_remap); run and results mark every line they write from a folder with a side
whose size is not zero "hashes remapped". Under --frozen no map is built.

Predictions file (run --predictions), format 2: {"format": 2, "sources": {"<id>": {"kind": "calibration",
"file": "<path>", "sha256": "<64 hex digits>"}}, "bands": {"<key>": {"low": <number>,
"high": <number>, "predicted": <number>, "source": "<id>"}}}, bands inclusive, with the predicted value a finite number
inside its band and the source an id of the sources table (1 to 40 lower-case letters, digits and hyphens); the file
is a string compare.py never opens. Format 1 is refused. Keys: "timing <shape> <n> <pr>" (a ratio row's PR over
main, or a PR-only row's PR value in ms), "small <input> <metric> <pr>" (likewise for one small-call input and
metric) and "fault <shape> <n> <side>" (the median of the side's process statistics). Rows below the recorded unit
have no key. Every headline key of the rows file needs a band; a file that lacks one is refused.

Python 3.8 or later, standard library only. Every program runs from an argument list, with its output captured and
its input from /dev/null. Outputs name paths relative to the work folder and never an absolute path, a host name or
a user name. Every refusal prints its own message and exits with status 2; nothing after a refusal runs. A run or
results stage that stops on a failed process writes its record so far, marked failed, and exits with status 3. A
run that finishes with a stopped row, or a results stage that finds a canonical result that differs, exits with
status 4.
"""
import argparse
import csv
import datetime
import errno
import fcntl
import fnmatch
import hashlib
import io
import json
import math
import os
import re
import resource
import shlex
import shutil
import signal
import statistics
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

KIT = os.path.dirname(os.path.realpath(__file__))
METHOD_PATH = os.path.join(KIT, "method.json")
SIDE_NAME = re.compile(r"^[a-z][a-z0-9]{0,15}$")
RESERVED_NAMES = {"runs", "logs", "fixtures", "records", "results"}
COMMIT = re.compile(r"^[0-9a-f]{40}$")
TOOLCHAIN_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
REFUSED_EXIT = 2


class Refusal(Exception):
    def __init__(self, code, message):
        Exception.__init__(self, message)
        self.code = code
        self.message = message
        # The folder marks and run deviations of the stage that refused, once known; main prints them first.
        self.marks = []


def refuse(code, message):
    raise Refusal(code, message)


def utc_now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for block in iter(lambda: fh.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def sha256_file_or_none(path):
    """sha256_file, or None when the path is not a regular file or cannot be read, so a recorded file that is
    missing, unreadable or replaced (by a folder, a FIFO or a device, which open() would block on) compares as
    changed instead of raising or hanging."""
    if not os.path.isfile(path):
        return None
    try:
        return sha256_file(path)
    except OSError:
        return None


def read_text(path):
    with open(path, encoding="utf-8") as fh:
        return fh.read()


def write_json(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8", newline="\n") as fh:
        json.dump(obj, fh, indent=1, sort_keys=False)
        fh.write("\n")
    os.replace(tmp, path)


def load_json(path, what):
    # A FIFO or a device in a file's place would block open() or read without end; refuse it instead.
    if os.path.exists(path) and not os.path.isfile(path):
        refuse("input", "cannot read %s: not a regular file" % what)
    try:
        with open(path, encoding="utf-8") as fh:
            return json.load(fh)
    except (OSError, ValueError, RecursionError) as exc:
        refuse("input", "cannot read %s: %s" % (what, exc.__class__.__name__))


def read_bytes(path):
    with open(path, "rb") as fh:
        return fh.read()


# ---------------------------------------------------------------------------------------------------------------
# Work folder, lock and environment


def take_lock(work):
    runs = os.path.join(work, "runs")
    os.makedirs(runs, exist_ok=True)
    fd = os.open(os.path.join(runs, ".lock"), os.O_RDWR | os.O_CREAT, 0o644)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as exc:
        os.close(fd)
        if exc.errno in (errno.EWOULDBLOCK, errno.EAGAIN, errno.EACCES):
            refuse("lock", "another compare.py run holds this work folder's runs/.lock; refusing a second run")
        raise
    return fd


def refused_variables(method, environ):
    """Names of refused variables that are set, in a fixed order (spec: Build, Flags; Host line, Refused)."""
    spec = method["refused_variables"]
    found = []
    for name in spec["names"]:
        if name in environ:
            found.append(name)
    for key in sorted(environ):
        if key in found:
            continue
        if any(key.startswith(p) for p in spec["prefixes"]):
            found.append(key)
        elif any(re.match(p, key) for p in spec["patterns"]):
            found.append(key)
    return found


def check_environment(method, frozen):
    found = refused_variables(method, os.environ)
    if found:
        name = found[0]
        refuse("env-" + name, "environment variable %s is set; compare.py sets the build and run environment itself "
               "and refuses %s (unset it and run again)" % (name, name))
    required = method["required_variables"]
    for name, value in sorted(required["always"].items()):
        if os.environ.get(name) != value:
            refuse("env-" + name, "%s must be set to %s so that a missing toolchain stops the run instead of "
                   "installing one (it is %s)" % (name, value, "unset" if name not in os.environ else "set to "
                                                   + json.dumps(os.environ[name])))
    if frozen:
        for name, value in sorted(required["frozen"].items()):
            if os.environ.get(name) != value:
                refuse("env-" + name, "%s must be set to %s for an offline (--frozen) run; pass --locked for a "
                       "networked run (it is %s)" % (name, value, "unset" if name not in os.environ else "set to "
                                                     + json.dumps(os.environ[name])))


def cargo_home():
    home = os.environ.get("CARGO_HOME") or os.path.join(os.path.expanduser("~"), ".cargo")
    return os.path.realpath(home)


def child_env(method, frozen, cargo_home_dir):
    """The environment every cargo, rustc and git call gets: a fixed list, nothing else inherited."""
    names = method["child_environment"]
    env = {}
    for name in names["inherit"]:
        if name in os.environ:
            env[name] = os.environ[name]
    if not frozen:
        for name in sorted(os.environ):
            if name in names["inherit_networked"] or any(name.startswith(p)
                                                          for p in names["inherit_networked_prefixes"]):
                if name != "CARGO_NET_OFFLINE":
                    env[name] = os.environ[name]
    env["CARGO_HOME"] = cargo_home_dir
    env["CARGO_TERM_COLOR"] = "never"
    for name, value in method["required_variables"]["always"].items():
        env[name] = value
    if frozen:
        for name, value in method["required_variables"]["frozen"].items():
            env[name] = value
    return env


def run_capture(argv, cwd, env, timeout, what, stderr=subprocess.STDOUT):
    """Runs argv and returns (exit code, stdout bytes). stderr is merged into stdout unless the caller passes
    another target (check_toolchain drops it)."""
    # subprocess raises FileNotFoundError for a missing working folder too, so check it first: the refusal below
    # then names only a missing program.
    if cwd is not None and not os.path.isdir(cwd):
        refuse("input", "%s: the folder it runs in is missing or not a folder" % what)
    try:
        proc = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=stderr, timeout=timeout)
    except FileNotFoundError:
        refuse("program", "%s: program %s not found" % (what, os.path.basename(argv[0])))
    except subprocess.TimeoutExpired:
        refuse("timeout", "%s did not finish within %d s" % (what, timeout))
    return proc.returncode, proc.stdout


# ---------------------------------------------------------------------------------------------------------------
# Host line (fields that need no program run)


def _read_first(path):
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            return fh.read().strip()
    except OSError:
        return None


def _cgroup_values():
    out = {"cpu.max": None, "memory.max": None}
    text = _read_first("/proc/self/cgroup")
    if not text:
        return out
    for line in text.splitlines():
        parts = line.split(":", 2)
        if len(parts) == 3 and parts[0] == "0":
            rel = parts[2].lstrip("/")
            for name in out:
                out[name] = _read_first(os.path.join("/sys/fs/cgroup", rel, name))
    return out


def _limit(which):
    soft, hard = resource.getrlimit(which)
    show = lambda v: "unlimited" if v == resource.RLIM_INFINITY else v
    return {"soft": show(soft), "hard": show(hard)}


def host_line(rustc_vv):
    cpu = None
    text = _read_first("/proc/cpuinfo") or ""
    for line in text.splitlines():
        if line.startswith("model name"):
            cpu = line.split(":", 1)[1].strip()
            break
    os_release = {}
    for line in (_read_first("/etc/os-release") or "").splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            if k in ("ID", "VERSION_ID"):
                os_release[k] = v.strip().strip('"')
    try:
        glibc = os.confstr("CS_GNU_LIBC_VERSION")
    except (ValueError, OSError):
        glibc = None
    boost = _read_first("/sys/devices/system/cpu/cpufreq/boost")
    no_turbo = _read_first("/sys/devices/system/cpu/intel_pstate/no_turbo")
    affinity = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else None
    return {
        "cpu_model": cpu,
        "online_cpus": _read_first("/sys/devices/system/cpu/online"),
        "smt_control": _read_first("/sys/devices/system/cpu/smt/control"),
        "cpufreq_governor": _read_first("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "cpufreq_boost": boost if boost is not None else (None if no_turbo is None else "no_turbo=" + no_turbo),
        "kernel_release": os.uname().release,
        "distribution": "%s %s" % (os_release.get("ID"), os_release.get("VERSION_ID")),
        "glibc": glibc,
        "glibc_package": None,
        "thp_enabled": _read_first("/sys/kernel/mm/transparent_hugepage/enabled"),
        "thp_defrag": _read_first("/sys/kernel/mm/transparent_hugepage/defrag"),
        "khugepaged_defrag": _read_first("/sys/kernel/mm/transparent_hugepage/khugepaged/defrag"),
        "overcommit_memory": _read_first("/proc/sys/vm/overcommit_memory"),
        "page_size": os.sysconf("SC_PAGE_SIZE"),
        "randomize_va_space": _read_first("/proc/sys/kernel/randomize_va_space"),
        "cgroup": _cgroup_values(),
        "affinity": _ranges(affinity) if affinity is not None else None,
        "rlimit_as": _limit(resource.RLIMIT_AS),
        "rlimit_stack": _limit(resource.RLIMIT_STACK),
        "rustc_vV": rustc_vv,
    }


def host_text(h):
    """The host line as one printed line: every field host_line records, rustc -vV with all its lines (joined by
    " | "). Never the host name."""
    fields = []
    for key, value in h.items():
        if key == "rustc_vV":
            continue
        fields.append("%s %s" % (key, json.dumps(value, sort_keys=True) if isinstance(value, (dict, list))
                                 else value))
    vv = h.get("rustc_vV") or []
    fields.append("rustc_vV %s" % (" | ".join(vv) if vv else None))
    return "; ".join(fields)


def _ranges(cpus):
    out, start, prev = [], None, None
    for c in cpus:
        if start is None:
            start = prev = c
        elif c == prev + 1:
            prev = c
        else:
            out.append("%d-%d" % (start, prev) if start != prev else str(start))
            start = prev = c
    if start is not None:
        out.append("%d-%d" % (start, prev) if start != prev else str(start))
    return ",".join(out)


# ---------------------------------------------------------------------------------------------------------------
# Toolchain


RUSTC_VV_KEYS = ("binary", "commit-hash", "commit-date", "host", "release", "LLVM version")
# What a recorded rustc -vV line may hold, as an allowlist so that no line can carry a folder: a known field whose
# value is one token of letters, digits and . _ + -, or the version line, "rustc <token>" and then parenthesised
# groups of such tokens and spaces.
RUSTC_VV_VALUE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._+-]*")
RUSTC_VERSION_LINE = re.compile(r"rustc [A-Za-z0-9][A-Za-z0-9._+-]*( \([A-Za-z0-9._+ -]*\))*")


def check_toolchain(method, toolchain, env, off_pin=None):
    """`rustc +<toolchain> -vV` against method.json's pin. A toolchain that does not answer always refuses; one that
    differs from the pin, or prints a field twice, refuses, unless `off_pin` is a list (prepare --any-toolchain),
    which then gets the message."""
    rustc = shutil.which("rustc", path=env.get("PATH"))
    if rustc is None:
        refuse("toolchain", "rustc not found on PATH")
    # stdout only: rustc prints -vV there, and a note on stderr (the rustup proxy's, say) could name a folder.
    code, out = run_capture([rustc, "+" + toolchain, "-vV"], None, env, 120, "rustc +%s -vV" % toolchain,
                            stderr=subprocess.DEVNULL)
    text = out.decode("utf-8", "replace")
    if code != 0:
        refuse("toolchain", "rustc +%s -vV failed (exit %d); is the toolchain installed? compare.py never installs "
               "one" % (toolchain, code))
    # Only rustc's own lines are kept and recorded, split at newlines only, and only in the shapes RUSTC_VV_VALUE
    # and RUSTC_VERSION_LINE allow: the host line prints these lines. Any other line, a known field with another
    # value included, is dropped like an unknown field; a dropped release or commit-hash then fails the pin check.
    fields, lines = {}, []
    for line in (l.rstrip() for l in text.split("\n") if l.strip()):
        key, value = line.split(": ", 1) if ": " in line else (None, "")
        # The value itself must be the token, with nothing around it, so the recorded line is exactly
        # "<key>: <token>": a space, tab, CR or Unicode line break before the token drops the line.
        if key in RUSTC_VV_KEYS and RUSTC_VV_VALUE.fullmatch(value):
            if key in fields:
                message = "rustc +%s -vV printed its %s field twice" % (toolchain, key)
                if off_pin is None:
                    refuse("toolchain", message)
                off_pin.append("toolchain: " + message)
                continue
            fields[key] = value
            lines.append(line)
        elif not lines and RUSTC_VERSION_LINE.fullmatch(line):
            lines.append(line)
    pin = method["toolchain"]
    if fields.get("release") != pin["release"] or fields.get("commit-hash") != pin["commit_hash"]:
        message = ("toolchain %s is rustc %s (commit %s); method.json pins rustc %s (commit %s); pass "
                   "--toolchain with a toolchain of the pinned release" % (
                       toolchain, fields.get("release"), (fields.get("commit-hash") or "?")[:9], pin["release"],
                       pin["commit_hash"][:9]))
        if off_pin is None:
            refuse("toolchain", message)
        off_pin.append("toolchain: " + message)
    return lines


def rustc_version(lines):
    """The version line check_toolchain kept, or "?" when it kept none (a version line in another shape is
    dropped, so the first kept line may be a field)."""
    return lines[0] if lines and lines[0].startswith("rustc ") else "?"


# ---------------------------------------------------------------------------------------------------------------
# Inputs


def check_kit_files(method):
    out = {}
    for rel, entry in sorted(method["kit_files"].items()):
        path = os.path.join(KIT, rel)
        if not os.path.isfile(path):
            refuse("kit-file", "kit file %s is missing" % rel)
        got = sha256_file_or_none(path)
        if got is None:
            refuse("kit-file", "kit file %s cannot be read" % rel)
        if got != entry["sha256"]:
            refuse("kit-file-digest", "kit file %s has SHA-256 %s; method.json pins %s" % (rel, got, entry["sha256"]))
        out[rel] = got
    path = os.path.join(KIT, "fixtures.sha256")
    if not os.path.isfile(path):
        refuse("kit-file", "kit file fixtures.sha256 is missing")
    got = sha256_file_or_none(path)
    if got is None:
        refuse("kit-file", "kit file fixtures.sha256 cannot be read")
    if got != method["fixtures_list_sha256"]:
        refuse("kit-file-digest", "kit file fixtures.sha256 has SHA-256 %s; method.json pins %s" % (
            got, method["fixtures_list_sha256"]))
    out["fixtures.sha256"] = got
    return out


def load_commits(path):
    data = load_json(path, "the commits file")
    if not isinstance(data, dict) or not isinstance(data.get("set"), str) or not isinstance(data.get("sides"), list):
        refuse("commits", "the commits file must be an object with a \"set\" name and a \"sides\" list")
    if not re.match(r"^[a-z][a-z0-9-]{0,31}$", data["set"]):
        refuse("commits", "commit set name %s is not of the form [a-z][a-z0-9-]*" % json.dumps(data["set"])[:40])
    sides = []
    for entry in data["sides"]:
        if not isinstance(entry, dict) or set(entry) != {"name", "commit"}:
            refuse("commits", "each side must be an object with exactly \"name\" and \"commit\"")
        name, commit = entry["name"], entry["commit"]
        if not isinstance(name, str) or not SIDE_NAME.match(name) or name in RESERVED_NAMES:
            refuse("commits", "side name %s is not allowed" % json.dumps(name)[:40])
        if not isinstance(commit, str) or not COMMIT.match(commit):
            refuse("commits", "side %s: commit must be 40 lower-case hex digits" % name)
        if name in [s["name"] for s in sides]:
            refuse("commits", "side name %s appears twice" % name)
        sides.append({"name": name, "commit": commit})
    if len(sides) < 2:
        refuse("commits", "the commits file must name at least two sides (the first is the base)")
    return data["set"], sides


# ---------------------------------------------------------------------------------------------------------------
# Trees


def git_child_env(environ):
    """The whole environment of every git child prepare runs: the caller's PATH and HOME; no system or global git
    configuration and no system attributes file; no replace refs (a clone's refs/replace/ would make git archive
    read another commit's tree); no lazy fetch (a partial clone refuses instead of downloading); and two settings at
    command-line scope, which also beat a clone's own configuration: no attributes file (core.attributesFile, whose
    default $HOME/.config/git/attributes GIT_CONFIG_GLOBAL does not cover) and no line-ending conversion
    (core.autocrlf). A caller's global core.autocrlf, filter or attributes would otherwise change what git archive
    writes. commit_blobs and check_archive_blobs then prove every archived file from the pinned commit id down, by
    hashing, so a route these settings miss (a clone's .git/info/attributes, a changed object) is refused, not
    trusted."""
    env = {k: environ[k] for k in ("PATH", "HOME") if k in environ}
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_ATTR_NOSYSTEM"] = "1"
    env["GIT_NO_REPLACE_OBJECTS"] = "1"
    env["GIT_NO_LAZY_FETCH"] = "1"
    env.update({"GIT_CONFIG_COUNT": "2", "GIT_CONFIG_KEY_0": "core.attributesFile", "GIT_CONFIG_VALUE_0": os.devnull,
                "GIT_CONFIG_KEY_1": "core.autocrlf", "GIT_CONFIG_VALUE_1": "false"})
    return env


def git_object_id(kind, content, oid_length):
    """The git object id of an object of this kind (blob, tree, commit) holding content: SHA-1 for a 40-digit id,
    SHA-256 for a 64-digit one."""
    h = hashlib.sha1() if oid_length == 40 else hashlib.sha256()
    h.update(b"%s %d\0" % (kind.encode("ascii"), len(content)))
    h.update(content)
    return h.hexdigest()


def git_blob_id(data, oid_length):
    """The git object id of a blob holding data."""
    return git_object_id("blob", data, oid_length)


def git_objects(git, repo, git_env, ids, commit):
    """{id: (type, content)} for each id, read raw through one `git cat-file --batch`. A missing object, or output in
    another shape, refuses. The caller hashes what it gets: this trusts git for nothing but the bytes."""
    try:
        proc = subprocess.run([git, "cat-file", "--batch"], cwd=repo, env=git_env,
                              input=b"".join(i.encode("ascii") + b"\n" for i in ids), stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, timeout=120)
    except FileNotFoundError:
        refuse("program", "git not found on PATH")
    except subprocess.TimeoutExpired:
        refuse("timeout", "git cat-file did not finish within 120 s")
    if proc.returncode != 0:
        refuse("archive-not-commit", "git cat-file failed (exit %d) reading commit %s's objects"
               % (proc.returncode, commit[:12]))
    out, pos, objects = proc.stdout, 0, {}
    for oid in ids:
        nl = out.find(b"\n", pos)
        header = out[pos:nl].split(b" ") if nl >= 0 else []
        if len(header) != 3 or header[0] != oid.encode("ascii") or not header[2].isdigit():
            refuse("archive-not-commit", "the repository does not hold object %s of commit %s" % (oid[:12],
                                                                                                    commit[:12]))
        end = nl + 1 + int(header[2])
        if out[end:end + 1] != b"\n":
            refuse("archive-not-commit", "git cat-file printed object %s in another shape" % oid[:12])
        objects[oid] = (header[1].decode("ascii", "replace"), out[nl + 1:end])
        pos = end + 1
    return objects


def tree_entries(content, oid_length, commit):
    """[(mode, name, child id)] of a raw tree object. A name must be UTF-8 and a plain path component."""
    raw = oid_length // 2
    entries, pos = [], 0
    while pos < len(content):
        sp = content.find(b" ", pos)
        nul = content.find(b"\0", sp + 1) if sp >= 0 else -1
        if sp < 0 or nul < 0 or nul + 1 + raw > len(content):
            refuse("archive-not-commit", "commit %s holds a tree object in another shape" % commit[:12])
        mode, name, child = content[pos:sp], content[sp + 1:nul], content[nul + 1:nul + 1 + raw].hex()
        pos = nul + 1 + raw
        try:
            text = name.decode("utf-8")
        except UnicodeDecodeError:
            refuse("archive-not-commit", "commit %s holds a path name that is not UTF-8" % commit[:12])
        if text in ("", ".", "..") or "/" in text or text.lower() == ".git":
            refuse("archive-not-commit", "commit %s holds the path name %s" % (commit[:12], json.dumps(text)[:40]))
        entries.append((mode.decode("ascii", "replace"), text, child))
    return entries


def commit_blobs(repo, commit, git_env):
    """{path: (mode, object id)} of every file in commit's tree, proved from the pinned commit id down: the commit
    object must hash to commit, each tree object to the id its parent names, and every entry must be a folder or a
    regular file blob (mode 100644 or 100755). So a replace ref, a changed object file or another repository state
    cannot change the list without a refusal; check_archive_blobs then hashes each archived file against it."""
    git = shutil.which("git", path=git_env.get("PATH"))
    if git is None:
        refuse("program", "git not found on PATH")
    n = len(commit)
    kind, content = git_objects(git, repo, git_env, [commit], commit)[commit]
    if kind != "commit" or git_object_id("commit", content, n) != commit:
        refuse("archive-not-commit", "the repository's object for commit %s does not hash to that id (a replaced "
               "or changed object)" % commit[:12])
    m = re.match(rb"tree ([0-9a-f]+)\n", content)
    if not m or len(m.group(1)) != n:
        refuse("archive-not-commit", "commit %s's object names no tree" % commit[:12])
    level, blobs, folders = [(m.group(1).decode("ascii"), "")], {}, set()
    while level:
        objects = git_objects(git, repo, git_env, sorted(set(oid for oid, _ in level)), commit)
        below = []
        for oid, prefix in level:
            kind, content = objects[oid]
            if kind != "tree" or git_object_id("tree", content, n) != oid:
                refuse("archive-not-commit", "commit %s: the repository's tree object %s does not hash to its id (a "
                       "replaced or changed object)" % (commit[:12], oid[:12]))
            for mode, name, child in tree_entries(content, n, commit):
                path = prefix + name
                if path in blobs or path in folders:
                    refuse("archive-not-commit", "commit %s names %s twice" % (commit[:12], json.dumps(path)[:80]))
                if mode == "40000":
                    folders.add(path)
                    below.append((child, path + "/"))
                elif mode in ("100644", "100755"):
                    blobs[path] = (mode, child)
                else:
                    refuse("archive-not-commit", "commit %s holds %s of mode %s, not a regular file"
                           % (commit[:12], json.dumps(path)[:80], mode))
        level = below
    return blobs


def check_archive_blobs(side, commit, tree, archived, blobs):
    """The unpacked archive must equal commit's tree exactly: the same paths, each file's bytes the commit's blob,
    and the executable bit as its mode says. archived is unpack's listing, blobs is commit_blobs'. Any difference is
    refused, whatever made it (an attribute, a filter, a conversion or a dropped file)."""
    if not blobs:
        refuse("archive-not-commit", "side %s: commit %s lists no files" % (side, commit[:12]))
    missing = sorted(set(blobs) - set(archived))
    extra = sorted(set(archived) - set(blobs))
    if missing or extra:
        what = ("drops %s" % json.dumps(missing[0])[:80]) if missing else ("adds %s" % json.dumps(extra[0])[:80])
        refuse("archive-not-commit", "side %s: the archive of %s %s (%d missing, %d extra)"
               % (side, commit[:12], what, len(missing), len(extra)))
    for rel in sorted(blobs):
        mode, oid = blobs[rel]
        full = os.path.join(tree, rel)
        with open(full, "rb") as fh:
            data = fh.read()
        if git_blob_id(data, len(oid)) != oid:
            refuse("archive-not-commit", "side %s: the archive's %s differs from commit %s's blob (an attribute, "
                   "filter or line-ending conversion changed it)" % (side, json.dumps(rel)[:80], commit[:12]))
        if bool(os.stat(full).st_mode & 0o111) != (mode == "100755"):
            refuse("archive-not-commit", "side %s: the archive's %s has another file mode than commit %s's %s"
                   % (side, json.dumps(rel)[:80], commit[:12], mode))
    return len(blobs)


def archive_side(repo, commit, git_env):
    git = shutil.which("git", path=git_env.get("PATH"))
    if git is None:
        refuse("program", "git not found on PATH")
    code, out = run_capture([git, "rev-parse", "--verify", "--quiet", commit + "^{commit}"], repo, git_env, 120,
                            "git rev-parse")
    if code != 0 or out.decode("ascii", "replace").strip() != commit:
        refuse("commit", "commit %s is not in the repository" % commit)
    try:
        proc = subprocess.run([git, "archive", "--format=tar", commit], cwd=repo, env=git_env,
                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=600)
    except subprocess.TimeoutExpired:
        refuse("timeout", "git archive did not finish within 600 s")
    if proc.returncode != 0:
        refuse("commit", "git archive %s failed (exit %d)" % (commit[:12], proc.returncode))
    return proc.stdout


def safe_member_name(name):
    if not name or name.startswith("/") or "\\" in name:
        return False
    parts = name.rstrip("/").split("/")
    return all(p not in ("", ".", "..") for p in parts)


def unpack(data, commit, dest):
    """Unpack a `git archive` tar into dest; return {relative path: sha256} of its regular files."""
    listing = {}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as tf:
        if tf.pax_headers.get("comment") != commit:
            refuse("commit", "the archive of %s does not carry that commit id" % commit[:12])
        for m in tf.getmembers():
            if not safe_member_name(m.name):
                refuse("archive", "archive member name %s is not a plain relative path" % json.dumps(m.name)[:80])
            target = os.path.join(dest, m.name.rstrip("/"))
            if m.isdir():
                os.makedirs(target, exist_ok=True)
            elif m.isfile():
                os.makedirs(os.path.dirname(target), exist_ok=True)
                blob = tf.extractfile(m).read()
                with open(target, "xb") as fh:
                    fh.write(blob)
                os.chmod(target, 0o755 if m.mode & 0o111 else 0o644)
                listing[m.name] = sha256_bytes(blob)
            else:
                refuse("archive", "archive member %s is not a regular file or folder" % m.name)
    return listing


def tree_listing(tree):
    listing, odd = {}, []
    for dirpath, dirnames, filenames in os.walk(tree):
        rel_dir = os.path.relpath(dirpath, tree)
        if rel_dir == ".":
            dirnames[:] = [d for d in dirnames if d != "target"]
        for d in dirnames:
            if os.path.islink(os.path.join(dirpath, d)):
                odd.append(d if rel_dir == "." else rel_dir + "/" + d)
        dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
        for name in filenames:
            rel = name if rel_dir == "." else rel_dir + "/" + name
            full = os.path.join(dirpath, name)
            if os.path.islink(full) or not os.path.isfile(full):
                odd.append(rel)
                continue
            # An unreadable file lists as None, so tree_check reports it as changed instead of raising.
            listing[rel] = sha256_file_or_none(full)
    return listing, odd


def tree_check(side, tree, expected, when):
    got, odd = tree_listing(tree)
    extra = sorted(set(got) - set(expected)) + sorted(odd)
    missing = sorted(set(expected) - set(got))
    changed = sorted(k for k in set(got) & set(expected) if got[k] != expected[k])
    if extra:
        refuse("tree-added", "tree check (%s) of side %s: %d file(s) not in the archive plus the kit files: %s" % (
            when, side, len(extra), ", ".join(extra[:5])))
    if changed:
        refuse("tree-changed", "tree check (%s) of side %s: %d file(s) differ from the archive or the kit: %s" % (
            when, side, len(changed), ", ".join(changed[:5])))
    if missing:
        refuse("tree-missing", "tree check (%s) of side %s: %d file(s) missing: %s" % (
            when, side, len(missing), ", ".join(missing[:5])))
    return {"ok": True, "files": len(got)}


# ---------------------------------------------------------------------------------------------------------------
# Self-test plants (spec: Self-tests and acceptance, Self-test stage)


def plant_spec(method, name):
    plants = method.get("selftest", {}).get("plants", {})
    if not isinstance(plants, dict) or name not in plants:
        refuse("plant", "--plant takes one of %s (method.json selftest); %s is not one of them" % (
            ", ".join(sorted(plants)) if isinstance(plants, dict) and plants else "no plant",
            json.dumps(name)[:40]))
    return plants[name]


def read_plant_patch(method, name):
    """The plant's patch bytes, refused unless they hash to method.json's pin. These bytes, and only these, are what
    git apply reads (on its standard input), so the digest checked is the digest applied."""
    spec = plant_spec(method, name)
    rel = spec["patch"]
    path = os.path.realpath(os.path.join(KIT, rel))
    if not safe_member_name(rel) or not path.startswith(KIT + "/") or not os.path.isfile(path):
        refuse("plant-digest", "the patch of plant %s (%s) is missing from the kit" % (name, rel))
    with open(path, "rb") as fh:
        data = fh.read()
    got = sha256_bytes(data)
    if got != spec["sha256"]:
        refuse("plant-digest", "the patch of plant %s (%s) has SHA-256 %s; method.json pins %s" % (
            name, rel, got, spec["sha256"]))
    return data, {"name": name, "patch": rel, "patch_sha256": got, "sides": {}}


def plant_sides(method, name, sides):
    """The sides the plant patches: every side after the base, each of which must be one the plant lists; the base
    side is never patched."""
    allowed = plant_spec(method, name)["sides"]
    if sides[0]["name"] in allowed:
        refuse("plant", "--plant never patches the base side; the commits file's first side is %s" % sides[0]["name"])
    out = []
    for s in sides[1:]:
        if s["name"] not in allowed:
            refuse("plant", "--plant %s patches the sides %s only; the commits file names side %s" % (
                name, ", ".join(allowed), s["name"]))
        out.append(s["name"])
    return out


def run_input(argv, cwd, env, data, timeout, what):
    try:
        proc = subprocess.run(argv, cwd=cwd, env=env, input=data, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              timeout=timeout)
    except FileNotFoundError:
        refuse("program", "%s: program %s not found" % (what, os.path.basename(argv[0])))
    except subprocess.TimeoutExpired:
        refuse("timeout", "%s did not finish within %d s" % (what, timeout))
    return proc.returncode, proc.stdout.decode("utf-8", "replace")


def apply_plant(work, side, tree, expected, data, plant, git_env):
    """git apply --check, then git apply, of the plant's patch bytes from the side's root. The side folder must lie
    outside any git work tree (git would otherwise apply the paths relative to that tree's root), git reads no
    global or system configuration, and the files that change must be exactly the files the patch names. Returns
    the patched listing."""
    git = shutil.which("git", path=git_env.get("PATH"))
    if git is None:
        refuse("program", "git not found on PATH")
    env = dict(git_env)
    env.update({"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CEILING_DIRECTORIES": work})
    code, out = run_capture([git, "rev-parse", "--is-inside-work-tree"], tree, env, 120, "git rev-parse")
    if code == 0:
        refuse("plant-apply", "side %s: the side folder is inside a git work tree; compare.py applies the plant only "
               "outside one" % side)
    code, numstat = run_input([git, "apply", "--numstat", "-"], tree, env, data, 120, "git apply --numstat")
    files = []
    for line in numstat.splitlines():
        f = line.split("\t")
        if code != 0 or len(f) != 3 or not safe_member_name(f[2]) or " => " in f[2] or f[2].startswith('"'):
            refuse("plant-apply", "side %s: git apply --numstat cannot list the plant's files plainly" % side)
        files.append(f[2])
    if not files or len(set(files)) != len(files):
        refuse("plant-apply", "side %s: the plant's patch names no file, or one file twice" % side)
    for rel in files:
        if rel not in expected:
            refuse("plant-apply", "side %s: the plant's patch names %s, which the side's archive does not hold" % (
                side, rel))
    code, check_out = run_input([git, "apply", "--check", "-v", "-"], tree, env, data, 120, "git apply --check")
    if code != 0:
        refuse("plant-apply", "side %s: git apply --check refused the plant's patch (exit %d): %s" % (
            side, code, " | ".join(check_out.splitlines()[-3:])[:300]))
    code, apply_out = run_input([git, "apply", "-v", "-"], tree, env, data, 120, "git apply")
    if code != 0:
        refuse("plant-apply", "side %s: git apply failed (exit %d)" % (side, code))
    got, odd = tree_listing(tree)
    added = sorted(set(got) - set(expected)) + sorted(odd)
    removed = sorted(set(expected) - set(got))
    changed = sorted(k for k in set(got) & set(expected) if got[k] != expected[k])
    if added or removed or changed != sorted(files):
        refuse("plant-apply", "side %s: the plant changed %s; the patch names exactly %s" % (
            side, ", ".join((added + removed + changed)[:5]) or "no file", ", ".join(sorted(files))))
    plant["sides"][side] = {"files": {rel: {"before": expected[rel], "after": got[rel]} for rel in sorted(files)},
                            "git_apply": [l for l in apply_out.splitlines() if l.strip()][:20]}
    patched = dict(expected)
    for rel in files:
        patched[rel] = got[rel]
    return patched


def folder_marks(method, record, work):
    """The marks every output line of run and results carries for this prepared folder: "planted <name>" for a
    planted folder (its plant and patch digest checked against method.json, and each patched file's digest against
    the side's checked listing), "off-pin" for a folder prepared with --any-toolchain or --base, "locks differ"
    when a side's rust/Cargo.lock differs from the base side's, and "hashes remapped" when a --locked prepare's hash
    remap has a side whose size is not zero."""
    marks, planted, off_pin = [], None, None
    plant = record.get("plant")
    if plant is not None:
        if not isinstance(plant, dict) or not isinstance(plant.get("name"), str):
            refuse("plant", "prepare.json's plant record is not readable")
        spec = plant_spec(method, plant["name"])
        if plant.get("patch_sha256") != spec["sha256"]:
            refuse("plant", "prepare.json records plant %s with patch SHA-256 %s; method.json pins %s" % (
                plant["name"], str(plant.get("patch_sha256"))[:16], spec["sha256"][:16]))
        for side, entry in sorted(plant.get("sides", {}).items()):
            if side not in record["trees"]:
                refuse("plant", "prepare.json records a plant on side %s, which it did not prepare" % side)
            listing = load_json(os.path.join(work, record["trees"][side]["listing"]), "a tree listing")
            for rel, d in sorted(entry["files"].items()):
                if listing.get(rel) != d.get("after"):
                    refuse("plant", "side %s: the planted file %s does not have the digest prepare recorded" % (
                        side, rel))
        planted = {"name": plant["name"], "patch_sha256": plant["patch_sha256"], "sides": sorted(plant.get("sides", {}))}
        marks.append("planted %s" % plant["name"])
    if record.get("off_pin") is not None:
        off_pin = list(record["off_pin"].get("reasons") or ["prepared off-pin"])
        marks.append("off-pin")
    if isinstance(record.get("locks"), dict) and record["locks"].get("mark"):
        marks.append("locks differ")
    if hashes_remapped(record):
        marks.append("hashes remapped")
    return marks, planted, off_pin


def hashes_remapped(record):
    """True when prepare.json records a --locked hash remap with a side whose map size is not zero."""
    remap = record.get("hash_remap")
    if not isinstance(remap, dict) or not isinstance(remap.get("per_side"), dict):
        return False
    return any(isinstance(r, dict) and r.get("size") != 0 for r in remap["per_side"].values())


def plant_rows_check(method, planted, rows):
    """A planted folder runs only the rows its plant lists, each on sides among the listed ones."""
    spec = plant_spec(method, planted["name"])
    allowed = {(r["part"], r["shape"], r["n"]): r["sides"] for r in spec["rows"] if r["part"] in spec["parts"]}
    for row in rows:
        sides = allowed.get((row["part"], row["shape"], row["n"]))
        if sides is None or not set(row["sides"]) <= set(sides):
            refuse("plant-rows", "this folder is planted (%s), which runs only %s; rows file line %s (%s %s %d on %s) "
                   "is not one of them" % (planted["name"], "; ".join("%s %s %d on %s" % (k[0], k[1], k[2],
                                                                                         ",".join(v))
                                                                        for k, v in sorted(allowed.items())),
                                           row.get("line"), row["part"], row["shape"], row["n"], ",".join(row["sides"])))


def cargo_config_check(work, cwd, home_dir, method):
    """Refuse a cargo config file in any folder from / down to cargo's working folder, or an unpinned one in
    cargo's home."""
    parts = os.path.realpath(cwd).split("/")
    for i in range(1, len(parts) + 1):
        folder = "/".join(parts[:i]) or "/"
        for name in ("config", "config.toml"):
            candidate = os.path.join(folder, ".cargo", name)
            if os.path.lexists(candidate):
                if candidate.startswith(work + "/"):
                    where = os.path.relpath(candidate, work)
                else:
                    where = "%s in a folder %d level(s) above the work folder" % (
                        ".cargo/" + name, len(work.split("/")) - i)
                refuse("cargo-config", "cargo would read a config file (%s); compare.py refuses to build with one"
                       % where)
    if os.path.lexists(os.path.join(home_dir, "config")):
        refuse("cargo-config", "cargo's home holds a legacy config file (CARGO_HOME/config); compare.py refuses it")
    home_config = os.path.join(home_dir, "config.toml")
    digest = None
    if os.path.lexists(home_config):
        digest = sha256_file(home_config)
        if digest not in method["cargo_home_config_sha256"]:
            refuse("cargo-config", "cargo's home config.toml has SHA-256 %s, which method.json does not list" % digest)
    return {"ok": True, "cargo_home_config_sha256": digest}


def crate_roots(home_dir, home_config_digest):
    """Folders that hold registry or vendored crate sources, each to be replaced by {crates}."""
    roots = []
    if home_config_digest is not None:
        for line in read_text(os.path.join(home_dir, "config.toml")).splitlines():
            m = re.match(r'^\s*directory\s*=\s*"([^"]+)"\s*$', line)
            if m:
                d = m.group(1)
                base = os.path.dirname(home_dir)
                roots.append(os.path.realpath(d if os.path.isabs(d) else os.path.join(base, d)))
    src = os.path.join(home_dir, "registry", "src")
    if os.path.isdir(src):
        for name in sorted(os.listdir(src)):
            roots.append(os.path.join(src, name))
    return roots


# ---------------------------------------------------------------------------------------------------------------
# Manifests: lock, release profile, lint tables (a small reader for the forms these files use)



BARE_KEY = re.compile(r"[A-Za-z0-9_-]+")
TOML_ESCAPES = {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r", '"': '"', "\\": "\\"}


def toml_key(text, i=0):
    """The TOML key at text[i:] (bare, "basic" or 'literal' parts joined by dots, with spaces around the dots) as a
    list of its parts, and the index after it and any spaces; (None, i) when no key starts there."""
    parts, n = [], len(text)
    while True:
        while i < n and text[i] in " \t":
            i += 1
        if i < n and text[i] == '"':
            j, out = i + 1, []
            while j < n and text[j] != '"':
                if text[j] == "\\":
                    e = text[j + 1:j + 2]
                    if e in ("u", "U"):
                        width = 4 if e == "u" else 8
                        digits = text[j + 2:j + 2 + width]
                        if len(digits) != width or not re.match(r"^[0-9A-Fa-f]+$", digits):
                            return None, i
                        out.append(chr(int(digits, 16)))
                        j += 2 + width
                        continue
                    if e not in TOML_ESCAPES:
                        return None, i
                    out.append(TOML_ESCAPES[e])
                    j += 2
                    continue
                out.append(text[j])
                j += 1
            if j >= n:
                return None, i
            parts.append("".join(out))
            i = j + 1
        elif i < n and text[i] == "'":
            j = text.find("'", i + 1)
            if j < 0:
                return None, i
            parts.append(text[i + 1:j])
            i = j + 1
        else:
            m = BARE_KEY.match(text, i)
            if not m:
                return None, i
            parts.append(m.group(0))
            i = m.end()
        while i < n and text[i] in " \t":
            i += 1
        if i < n and text[i] == ".":
            i += 1
            continue
        return parts, i


def toml_header(line):
    """The key of a [table] or [[array of tables]] header line as a list of parts, or None for any other line."""
    double = line.startswith("[[")
    if not line.startswith("["):
        return None
    parts, end = toml_key(line, 2 if double else 1)
    close = "]]" if double else "]"
    if parts is None or not line.startswith(close, end):
        return None
    tail = line[end + len(close):].strip()
    return parts if not tail or tail.startswith("#") else None


def toml_entries(text):
    """(table, stripped line) for every key line, skipping blanks and comments. A table name is written in one
    form (quotes and spaces removed), so [workspace."lints".rust] reads as workspace.lints.rust."""
    table, out = "", []
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = toml_header(line)
        if parts is not None:
            table = ".".join(parts)
            out.append((table, None))
            continue
        out.append((table, line))
    return out


def lock_packages(text):
    pkgs, cur = {}, None
    for raw in text.splitlines():
        line = raw.strip()
        if line == "[[package]]":
            cur = {}
            pkgs.setdefault("__list", []).append(cur)
            continue
        if line.startswith("["):
            cur = None
            continue
        if cur is not None and "=" in line:
            k, v = [p.strip() for p in line.split("=", 1)]
            if k in ("name", "version", "source", "checksum") and len(v) >= 2 and v[0] == '"' and v[-1] == '"':
                cur[k] = v[1:-1]
    out = {}
    for p in pkgs.get("__list", []):
        key = "%s %s %s" % (p.get("name"), p.get("version"), p.get("source", "(local)"))
        out[key] = p.get("checksum")
    return out


def lock_compare(base_lock, other_lock):
    a, b = lock_packages(base_lock), lock_packages(other_lock)
    diffs = []
    for key in sorted(set(a) | set(b)):
        if key not in a:
            diffs.append("added " + key)
        elif key not in b:
            diffs.append("removed " + key)
        elif a[key] != b[key]:
            diffs.append("checksum " + key)
    return diffs


TOML_INT_MIN, TOML_INT_MAX = -2 ** 63, 2 ** 63 - 1


def release_profile(text):
    """The [profile.release] table of a manifest as Python's own TOML reader (tomllib, Python 3.11 or later) reads
    it, subtables included, or None when the manifest sets none. A quoted, dotted, inline or escaped spelling
    therefore reads as the key it names. Raises ImportError without tomllib, ValueError on text that is not TOML or
    on a table integer outside TOML's 64-bit range (tomllib reads any size; TOML and cargo refuse one), and
    RecursionError on nesting too deep to read."""
    import tomllib
    profile = tomllib.loads(text).get("profile")
    table = profile.get("release") if isinstance(profile, dict) else profile
    toml_ints_in_range(table)
    return table


def toml_ints_in_range(value):
    """Raises ValueError when value, as tomllib returns it, holds an integer outside TOML's 64-bit signed range."""
    if isinstance(value, dict):
        for v in value.values():
            toml_ints_in_range(v)
    elif isinstance(value, list):
        for v in value:
            toml_ints_in_range(v)
    elif isinstance(value, int) and not isinstance(value, bool) and not TOML_INT_MIN <= value <= TOML_INT_MAX:
        raise ValueError("an integer outside TOML's 64-bit range")


def profile_canonical(table):
    """A release profile table as one string in which every value carries its TOML type, so true and 1, 1 and 1.0,
    and a date and a string that spells it all differ (Python's == calls the first two pairs equal), while nan
    equals nan (Python's == says it does not)."""
    def tagged(value):
        if isinstance(value, dict):
            return ["table", [[k, tagged(value[k])] for k in sorted(value)]]
        if isinstance(value, list):
            return ["array", [tagged(v) for v in value]]
        return [type(value).__name__, repr(value)]
    return json.dumps(tagged(table))


def profile_plain(value):
    """A release profile as plain JSON for prepare.json. A value JSON cannot hold (a date or time, nan or an
    infinity) is recorded as its TOML spelling; the record's manifest digest names the exact text."""
    if isinstance(value, dict):
        return {k: profile_plain(value[k]) for k in sorted(value)}
    if isinstance(value, list):
        return [profile_plain(v) for v in value]
    if isinstance(value, (str, bool, int)) or (isinstance(value, float) and math.isfinite(value)):
        return value
    return value.isoformat() if hasattr(value, "isoformat") else repr(value)


def profile_check(base, base_bytes, name, data):
    """Refuses unless side name's rust/Cargo.toml (data, bytes) sets the same [profile.release] as the base side's,
    and says how the side passed. Equal bytes pass at once. Otherwise both manifests are read with tomllib and their
    tables compared in profile_canonical's form; without tomllib (Python before 3.11) compare.py refuses rather than
    read TOML by hand, since a hand-written reader that strings or escapes can mislead would let a changed profile
    through. Text release_profile cannot read (not UTF-8 TOML, an integer outside 64 bits, nesting too deep) is
    refused too, with the reason."""
    if data == base_bytes:
        return "rust/Cargo.toml equal to %s's" % base
    try:
        mine = profile_canonical(release_profile(data.decode("utf-8")))
        theirs = profile_canonical(release_profile(base_bytes.decode("utf-8")))
    except ImportError:
        refuse("profile", "side %s changes rust/Cargo.toml; checking its [profile.release] needs Python 3.11 or "
               "later (tomllib), so compare.py refuses" % name)
    except (ValueError, RecursionError) as exc:
        refuse("profile", "side %s: rust/Cargo.toml or %s's cannot be read as TOML (%s: %s)" % (
            name, base, exc.__class__.__name__, str(exc)[:120]))
    if mine != theirs:
        refuse("profile", "side %s changes [profile.release] relative to %s: %s, against %s" % (
            name, base, mine[:200], theirs[:200]))
    return "release profile equal to %s's" % base


def profile_record(base, base_bytes, per_side):
    """prepare.json's profile record: the base side's manifest digest (every side passed against it), how each other
    side passed, and the base's release profile as tomllib reads it in profile_plain's form ({} when the base sets
    none), or None when it cannot be read here (no tomllib before Python 3.11, or text release_profile refuses)."""
    try:
        table = release_profile(base_bytes.decode("utf-8"))
        table = {} if table is None else profile_plain(table)
    except (ImportError, ValueError, RecursionError):
        table = None
    return {"ok": True, "base": base, "manifest_sha256": sha256_bytes(base_bytes), "per_side": per_side,
            "release_profile": table}


LINT_LEVEL = re.compile(r"""level\s*=\s*["']([a-z]+)["']""")
LINT_PLAIN = re.compile(r"""^([A-Za-z0-9_-]+)\s*=\s*["']([a-z]+)["']\s*(#.*)?$""")
LINT_TABLE = re.compile(r"""^([A-Za-z0-9_-]+)\s*=\s*\{(.*)\}\s*(#.*)?$""")
LINT_TOOLS = {"rust": "", "clippy": "clippy::"}


def lint_flags(manifest_texts):
    """The --<level>=<lint> flags cargo derives from [workspace.lints] and [lints] tables."""
    flags = set()
    for text in manifest_texts:
        for table, line in toml_entries(text):
            if line is None:
                continue
            tool = None
            for prefix in ("workspace.lints.", "lints."):
                if table.startswith(prefix) and table[len(prefix):] in LINT_TOOLS:
                    tool = table[len(prefix):]
            if tool is None:
                if table == "lints" and line.replace(" ", "") != "workspace=true":
                    refuse("manifest", "a [lints] table entry compare.py cannot read: %s" % line[:60])
                continue
            m = LINT_PLAIN.match(line)
            if m:
                name, level = m.group(1), m.group(2)
            else:
                m = LINT_TABLE.match(line)
                lv = LINT_LEVEL.search(m.group(2)) if m else None
                if not m or not lv:
                    refuse("manifest", "a lint table entry compare.py cannot read: %s" % line[:60])
                name, level = m.group(1), lv.group(1)
            if level not in ("allow", "warn", "deny", "forbid", "expect"):
                refuse("manifest", "unknown lint level %s" % level)
            flags.add("--%s=%s%s" % (level, LINT_TOOLS[tool], name))
    return flags


# ---------------------------------------------------------------------------------------------------------------
# Effective flags

TWO_TOKEN = {"--crate-name", "--crate-type", "--out-dir", "-L", "-l", "--extern", "--check-cfg", "--cap-lints", "-C",
             "--cfg", "-D", "-F", "-W", "-A", "--target", "--emit", "--edition", "--error-format", "--json",
             "--diagnostic-width", "-o", "--sysroot", "--remap-path-prefix", "-Z", "--print", "--codegen",
             "--explain", "--crate-attr", "--env-set"}
RUNNING = re.compile(r"^\s*Running `(.*)`\s*$")
ABSOLUTE = re.compile(r"(^|[=:,(\s])/")


class Normalizer(object):
    def __init__(self, side_root, target_root, crates_roots):
        self.pairs = sorted([(target_root, "{target}"), (side_root, "{side}")] +
                            [(r, "{crates}") for r in crates_roots], key=lambda p: -len(p[0]))

    def token(self, tok):
        for root, ph in self.pairs:
            if root and root in tok:
                tok = tok.replace(root, ph)
        return tok


def text_normalizer(work, side_root, target_root, crates_roots, home_dir):
    pairs = [(target_root, "{target}"), (side_root, "{side}"), (work, "{work}"), (home_dir, "{cargo_home}")]
    pairs += [(r, "{crates}") for r in crates_roots]
    rustup = os.environ.get("RUSTUP_HOME") or os.path.join(os.path.expanduser("~"), ".rustup")
    pairs += [(os.path.realpath(rustup), "{rustup_home}"), (rustup, "{rustup_home}")]
    home = os.path.expanduser("~")
    pairs += [(os.path.realpath(home), "{home}"), (home, "{home}")]
    pairs = sorted([p for p in pairs if p[0] and p[0] != "/"], key=lambda p: -len(p[0]))

    def norm(text):
        for root, ph in pairs:
            text = text.replace(root, ph)
        return text
    return norm


def parse_rustc_lines(text, normalizer):
    """Every rustc line of a cargo -v log, as (raw tokens, normalized tokens)."""
    out = []
    for line in text.splitlines():
        m = RUNNING.match(line)
        if not m:
            continue
        try:
            toks = shlex.split(m.group(1))
        except ValueError:
            refuse("flags", "a cargo Running line could not be split into arguments")
        if not toks or os.path.basename(toks[0]) != "rustc":
            continue
        norm = ["rustc"]
        i = 1
        while i < len(toks):
            t = toks[i]
            if t.startswith("--diagnostic-width="):
                i += 1
                continue
            if t == "--diagnostic-width":
                i += 2
                continue
            n = normalizer.token(t)
            if ABSOLUTE.search(n):
                refuse("flags", "a rustc line keeps an absolute path after normalization (token %d of a %s line)" % (
                    len(norm), norm[norm.index("--crate-name") + 1] if "--crate-name" in norm else "rustc"))
            norm.append(n)
            i += 1
        out.append(norm)
    return out


def split_items(tokens):
    """(flag, value) items of a normalized rustc line; a positional token is ("<src>", token)."""
    items, i = [], 1
    while i < len(tokens):
        t = tokens[i]
        if t in TWO_TOKEN:
            if i + 1 >= len(tokens):
                refuse("flags", "a rustc line ends after %s" % t)
            items.append((t, tokens[i + 1]))
            i += 2
        elif t.startswith("--") and "=" in t:
            k, v = t.split("=", 1)
            items.append((k, v))
            i += 1
        elif t.startswith("-"):
            items.append((t, None))
            i += 1
        else:
            items.append(("<src>", t))
            i += 1
    return items


def describe_unit(tokens):
    items = split_items(tokens)
    u = {"crate_name": None, "src": None, "crate_types": [], "extra": None, "metadata": None, "out_dir": None,
         "externs": [], "features": [], "test": False, "cap_lints": False, "items": items}
    for k, v in items:
        if k == "--crate-name":
            u["crate_name"] = v
        elif k == "<src>":
            if u["src"] is not None:
                refuse("flags", "a rustc line names two source files")
            u["src"] = v
        elif k == "--crate-type":
            u["crate_types"].append(v)
        elif k == "-C" and v.startswith("extra-filename="):
            u["extra"] = v[len("extra-filename="):]
        elif k == "-C" and v.startswith("metadata="):
            u["metadata"] = v[len("metadata="):]
        elif k == "--out-dir":
            u["out_dir"] = v
        elif k == "--extern":
            u["externs"].append(v)
        elif k == "--cfg" and v.startswith("feature="):
            u["features"].append(v[len("feature="):].strip('"'))
        elif k == "--test":
            u["test"] = True
        elif k == "--cap-lints":
            u["cap_lints"] = True
    if not u["crate_name"] or not u["src"] or u["extra"] is None:
        refuse("flags", "a rustc line lacks --crate-name, a source file or -C extra-filename")
    u["member"] = not u["src"].startswith("{crates}/")
    return u


def package_of(u):
    if u["member"]:
        return u["src"].split("/", 1)[0]
    rel = u["src"][len("{crates}/"):].split("/")
    m = re.match(r"^(.*)-(\d+\.\d+\.\d+[^/]*)$", rel[0])
    if not m:
        refuse("flags", "cannot read the package of a crate source path")
    return m.group(1)


def build_script_outputs(target_root, normalizer):
    """{package name: set of (flag, value) the package's build script printed}."""
    out = {}
    build = os.path.join(target_root, "release", "build")
    if not os.path.isdir(build):
        return out
    for d in sorted(os.listdir(build)):
        path = os.path.join(build, d, "output")
        if not os.path.isfile(path):
            continue
        pkg = d.rsplit("-", 1)[0]
        allowed = out.setdefault(pkg, set())
        for line in read_text(path).splitlines():
            m = re.match(r"^cargo::?(rustc-cfg|rustc-link-search|rustc-link-lib)=(.*)$", line.strip())
            if not m:
                continue
            kind, value = m.group(1), normalizer.token(m.group(2))
            if kind == "rustc-cfg":
                allowed.add(("--cfg", value))
            elif kind == "rustc-link-search":
                allowed.add(("-L", value))
            else:
                allowed.add(("-l", value))
    return out


def value_allowed(patterns, value):
    for p in patterns:
        if value is None:
            if p == "":
                return True
            continue
        if fnmatch.fnmatchcase(value, p):
            return True
    return False


def classify_units(units):
    by_file = {}
    for key, u in units.items():
        by_file[u["crate_name"] + u["extra"]] = key
    deps = {}
    for key, u in units.items():
        ds = []
        for ext in u["externs"]:
            if "=" not in ext:
                continue
            fname = ext.split("=", 1)[1].rsplit("/", 1)[-1]
            m = re.match(r"^lib(.+)\.(rlib|rmeta|so)$", fname)
            if not m or m.group(1) not in by_file:
                refuse("flags", "an --extern of unit %s names no unit of this build" % u["crate_name"])
            ds.append(by_file[m.group(1)])
        deps[key] = ds
    roots = [k for k, u in units.items() if "proc-macro" in u["crate_types"]
             or u["crate_name"].startswith("build_script_")]
    host, stack = set(), list(roots)
    while stack:
        k = stack.pop()
        if k in host:
            continue
        host.add(k)
        stack.extend(deps[k])
    for k, ds in deps.items():
        if k in host:
            continue
        for d in ds:
            if d in host and "proc-macro" not in units[d]["crate_types"]:
                refuse("flags", "unit %s is used by both host and target units" % units[d]["crate_name"])
    return host


def check_unit_flags(u, host, allow, printed, lints):
    """Refuse any flag the spec's allowlists do not admit for this unit."""
    lists = [allow["structural"]]
    lists.append(allow["host"] if host else allow["target"])
    if not u["member"]:
        lists.append(allow["dependency"])
    if u["crate_name"] in allow["test_crates"]:
        lists.append(allow["test"])
    for k, v in u["items"]:
        if k == "<src>":
            continue
        if any(k in lst and value_allowed(lst[k], v) for lst in lists):
            continue
        if (k, v) in printed:
            continue
        flag = k if v is None else "%s=%s" % (k, v) if k.startswith("--") else "%s %s" % (k, v)
        if k in allow["lint_flags"] and u["member"] and not host and flag in lints:
            continue
        refuse("flags", "unit %s (%s) carries a flag the allowlist refuses: %s" % (
            u["crate_name"], "host" if host else "target", flag[:120]))


def unit_key(u, kind):
    types = ",".join(u["crate_types"]) if u["crate_types"] else ("test" if u["test"] else "-")
    return "%s %s %s %s" % (u["crate_name"], u["src"], types, kind)


def fingerprint_units(target_root):
    out = {}
    fp = os.path.join(target_root, "release", ".fingerprint")
    if not os.path.isdir(fp):
        return out
    for d in sorted(os.listdir(fp)):
        entries = [e for e in os.listdir(os.path.join(fp, d))
                   if e != "invoked.timestamp" and not e.startswith("dep-") and not e.endswith(".json")
                   and not e.startswith("output-")]
        compile_entries = [e for e in entries if not e.startswith("run-")]
        if compile_entries:
            out["-" + d.rsplit("-", 1)[1]] = (d, sorted(compile_entries))
    return out


def effective_flags(side, logs, normalizer, target_root, allow, lints):
    lines = []
    for text in logs:
        lines.extend(parse_rustc_lines(text, normalizer))
    by_extra = {}
    repeats = 0
    for toks in lines:
        u = describe_unit(toks)
        u["tokens"] = toks
        prev = by_extra.get(u["extra"])
        if prev is not None:
            repeats += 1
            if prev["tokens"] != toks:
                refuse("flags", "side %s: unit %s was compiled twice with different lines" % (side, u["crate_name"]))
            continue
        by_extra[u["extra"]] = u
    fingerprints = fingerprint_units(target_root)
    for extra, (d, entries) in sorted(fingerprints.items()):
        if extra not in by_extra:
            refuse("missing-unit-line", "side %s: unit %s (%s) was built but neither cargo command printed its rustc "
                   "line" % (side, d.rsplit("-", 1)[0], entries[0]))
    units = {}
    for extra, u in by_extra.items():
        units[extra] = u
    host = classify_units(units)
    printed = build_script_outputs(target_root, normalizer)
    out = {}
    for extra, u in units.items():
        kind = "host" if extra in host else "target"
        check_unit_flags(u, extra in host, allow, printed.get(package_of(u), set()), lints)
        key = unit_key(u, kind)
        if key in out:
            key = "%s features=%s" % (key, ",".join(sorted(u["features"])))
            if key in out:
                refuse("flags", "side %s: two units share the key %s" % (side, key))
        out[key] = {"kind": kind, "member": u["member"], "metadata": u["metadata"], "line": u["tokens"],
                    "features": sorted(u["features"])}
    return dict(sorted(out.items())), {"rustc_lines": len(lines), "repeated_lines": repeats,
                                       "fingerprint_units": len(fingerprints)}


def frozen_differences(side, units, frozen):
    """Every difference between a side's units and method.json's frozen lines, as (code, message), in the order
    compare_frozen refuses them: the first one is what a pinned prepare refuses."""
    for key in frozen:
        if key not in units:
            yield ("missing-unit-line", "side %s: method.json lists unit %s, but the build printed no rustc line "
                   "for it" % (side, key))
    for key in units:
        if key not in frozen:
            yield ("flags-mismatch", "side %s: unit %s was built but method.json does not list it" % (side, key))
    for key, entry in units.items():
        if key not in frozen:
            continue
        want, got = frozen[key]["line"], entry["line"]
        for i in range(max(len(want), len(got))):
            w = want[i] if i < len(want) else "<end>"
            g = got[i] if i < len(got) else "<end>"
            if w != g:
                yield ("flags-mismatch", "side %s: unit %s differs from method.json at token %d: frozen %s, built %s"
                       % (side, key, i, json.dumps(w)[:100], json.dumps(g)[:100]))
                break
        if frozen[key].get("kind") != entry["kind"]:
            yield ("flags-mismatch", "side %s: unit %s is a %s unit; method.json says %s" % (
                side, key, entry["kind"], frozen[key].get("kind")))


def compare_frozen(side, units, frozen):
    for code, message in frozen_differences(side, units, frozen):
        refuse(code, message)


# Hash remap under --locked (spec: Build, Hash remap under --locked). Cargo's 16-digit unit hashes sit in exactly four
# places of a normalized rustc line: the value of a `-C metadata=` token, of a `-C extra-filename=-` token, the file
# name of an `--extern` token (lib<crate>-<hash>.rlib, .rmeta or .so) and an `--out-dir` token that names a build
# script's folder (build/<package>-<hash>). Each pattern below matches one of those tokens whole; a token in any other
# position is never rewritten, so a 16-digit hex run anywhere else stays as built and the exact comparison sees it.
REMAP_HASH = re.compile(r"^[0-9a-f]{16}\Z")
REMAP_EXTERN = re.compile(r"^([^=]+=(?:.*/)?lib[^/]+-)([0-9a-f]{16})(\.(?:rlib|rmeta|so))\Z")
REMAP_OUT_DIR = re.compile(r"^(.*/build/[^/]+-)([0-9a-f]{16})\Z")


def unit_slots(line):
    """A line's -C metadata and -C extra-filename hashes, in line order, as ("metadata" | "extra", hash)."""
    out = []
    for i in range(1, len(line)):
        if line[i - 1] != "-C":
            continue
        t = line[i]
        if t.startswith("metadata=") and REMAP_HASH.match(t[len("metadata="):]):
            out.append(("metadata", t[len("metadata="):]))
        elif t.startswith("extra-filename=-") and REMAP_HASH.match(t[len("extra-filename=-"):]):
            out.append(("extra", t[len("extra-filename=-"):]))
    return out


def rewrite_line(side, key, line, hmap):
    """The line with the hash of each of the four places replaced through hmap; a hash hmap does not hold refuses
    hash-remap-unknown."""
    def through(h):
        if h not in hmap:
            refuse("hash-remap-unknown", "side %s: unit %s holds hash %s, which no unit's -C metadata or -C "
                   "extra-filename pairs with a frozen hash" % (side, key, h))
        return hmap[h]
    out = [line[0]] if line else []
    for i in range(1, len(line)):
        t, prev = line[i], line[i - 1]
        if prev == "-C" and t.startswith("metadata=") and REMAP_HASH.match(t[len("metadata="):]):
            t = "metadata=" + through(t[len("metadata="):])
        elif prev == "-C" and t.startswith("extra-filename=-") and REMAP_HASH.match(t[len("extra-filename=-"):]):
            t = "extra-filename=-" + through(t[len("extra-filename=-"):])
        elif prev == "--extern":
            m = REMAP_EXTERN.match(t)
            if m:
                t = m.group(1) + through(m.group(2)) + m.group(3)
        elif prev == "--out-dir":
            m = REMAP_OUT_DIR.match(t)
            if m:
                t = m.group(1) + through(m.group(2))
        out.append(t)
    return out


def hash_remap(side, units, frozen):
    """One side's map from built hash to frozen hash, and its units with every line rewritten through it. Each built
    unit is matched to its frozen line by its unit key, and its -C metadata and -C extra-filename values are paired with
    the frozen line's, in line order. A built hash paired with two frozen hashes refuses hash-remap-forward; two built
    hashes paired with one frozen hash refuse hash-remap-reverse. The size is the number of pairs whose hashes
    differ."""
    forward, reverse = {}, {}
    for key in sorted(units):
        if key not in frozen:
            continue
        built, want = unit_slots(units[key]["line"]), unit_slots(frozen[key]["line"])
        for (bk, b), (fk, f) in zip(built, want):
            if bk != fk:
                continue
            if forward.get(b, f) != f:
                refuse("hash-remap-forward", "side %s: built hash %s pairs with frozen hash %s and with %s "
                       "(unit %s)" % (side, b, forward[b], f, key))
            if reverse.get(f, b) != b:
                refuse("hash-remap-reverse", "side %s: frozen hash %s pairs with built hash %s and with %s "
                       "(unit %s)" % (side, f, reverse[f], b, key))
            forward[b] = f
            reverse[f] = b
    rewritten = {}
    for key, entry in units.items():
        e = dict(entry)
        e["line"] = rewrite_line(side, key, entry["line"], forward)
        rewritten[key] = e
    return rewritten, {"size": sum(1 for b, f in forward.items() if b != f), "pairs": len(forward)}


def frozen_side_differences(side, units, frozen, locked):
    """Every difference between a side's units and its frozen lines, as compare_frozen orders them, and the side's
    hash remap record. Under --frozen no map is built and the lines are compared as built (None for the record). Under
    --locked a unit missing from either set is named first, as compare_frozen names it; then the map is built and every
    line rewritten through it (a remap refusal is the one difference), and the rewritten lines are compared token by
    token."""
    if not locked:
        return list(frozen_differences(side, units, frozen)), None
    missing = list(frozen_differences(side, {}, {k: frozen[k] for k in frozen if k not in units}))
    extra = list(frozen_differences(side, {k: units[k] for k in units if k not in frozen}, {}))
    if missing or extra:
        return missing + extra, None
    try:
        rewritten, record = hash_remap(side, units, frozen)
    except Refusal as r:
        return [(r.code, r.message)], None
    return list(frozen_differences(side, rewritten, frozen)), record


def check_frozen_side(side, units, frozen, locked):
    """Refuse the first difference frozen_side_differences finds; otherwise return the side's hash remap record."""
    diffs, record = frozen_side_differences(side, units, frozen, locked)
    if diffs:
        refuse(diffs[0][0], diffs[0][1])
    return record


# ---------------------------------------------------------------------------------------------------------------
# Fixtures


def fixture_run_limits(method):
    """method.json's fixture_run block, the limits kit_fixtures runs under, checked before use."""
    fr = method.get("fixture_run")
    if (not isinstance(fr, dict) or set(fr) != {"rlimit_as_bytes", "core_dumps", "timeout_s"}
            or not isinstance(fr["rlimit_as_bytes"], int) or isinstance(fr["rlimit_as_bytes"], bool)
            or fr["rlimit_as_bytes"] <= 0 or fr["core_dumps"] is not False
            or not isinstance(fr["timeout_s"], int) or isinstance(fr["timeout_s"], bool) or fr["timeout_s"] <= 0):
        refuse("method", "method.json's fixture_run block must hold rlimit_as_bytes and timeout_s as positive "
               "integers and core_dumps false")
    return fr


def fixture_limits(fr):
    """The child's limits before exec: RLIMIT_AS from fixture_run, and no core dumps."""
    def apply():
        resource.setrlimit(resource.RLIMIT_AS, (fr["rlimit_as_bytes"], fr["rlimit_as_bytes"]))
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    return apply


def expected_fixtures():
    out = {}
    for n, line in enumerate(read_text(os.path.join(KIT, "fixtures.sha256")).splitlines(), 1):
        m = re.match(r"^([0-9a-f]{64})  (\S+)$", line)
        if not m or m.group(2) in out:
            refuse("fixtures", "fixtures.sha256 line %d is not '<sha256>  <path>' or repeats a path" % n)
        out[m.group(2)] = m.group(1)
    return out


def run_fixtures(side, binary, rows_path, out_dir, work, fr):
    try:
        proc = subprocess.run([binary, rows_path, out_dir], preexec_fn=fixture_limits(fr), stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=fr["timeout_s"],
                              env={"PATH": "/usr/bin:/bin"}, cwd=work)
    except subprocess.TimeoutExpired:
        refuse("fixtures", "side %s: kit_fixtures did not finish within %d s" % (side, fr["timeout_s"]))
    if proc.returncode != 0:
        refuse("fixtures", "side %s: kit_fixtures exited with status %d" % (side, proc.returncode))
    got = {}
    for dirpath, _, filenames in os.walk(out_dir):
        for name in filenames:
            full = os.path.join(dirpath, name)
            got[os.path.relpath(full, out_dir).replace(os.sep, "/")] = sha256_file(full)
    want = expected_fixtures()
    missing = sorted(set(want) - set(got))
    extra = sorted(set(got) - set(want))
    differ = sorted(k for k in set(want) & set(got) if want[k] != got[k])
    if missing or extra or differ:
        refuse("fixtures-digest", "side %s: fixture texts differ from fixtures.sha256: %d differ (%s), %d missing, "
               "%d extra" % (side, len(differ), ", ".join(differ[:3]), len(missing), len(extra)))
    return {"ok": True, "files": len(got), "stdout": proc.stdout.decode("utf-8", "replace").strip()}


# ---------------------------------------------------------------------------------------------------------------
# prepare


def prepare(args):
    method = load_json(METHOD_PATH, "method.json")
    work = os.path.realpath(args.work)
    frozen_mode = not args.locked
    toolchain = args.toolchain or method["toolchain"]["default_name"]
    if not TOOLCHAIN_NAME.match(toolchain):
        refuse("toolchain", "toolchain name %s is not allowed" % json.dumps(toolchain)[:40])
    plant = getattr(args, "plant", None)
    base = getattr(args, "base", None)
    any_toolchain = bool(getattr(args, "any_toolchain", False))
    if plant is not None:
        plant_spec(method, plant)
    if base is not None and not COMMIT.match(base):
        refuse("base", "--base takes a full commit SHA, 40 lower-case hex digits; %s is not one" % json.dumps(
            base)[:48])
    if args.freeze_lines and (plant is not None or base is not None or any_toolchain):
        refuse("args", "--freeze-lines writes the lines method.json freezes; it is refused with --plant, "
               "--any-toolchain and --base")
    if os.path.exists(work) and not os.path.isdir(work):
        refuse("work", "the work folder path is not a folder")
    lock = take_lock(work)
    leftovers = sorted(n for n in os.listdir(work) if n != "runs")
    if leftovers or sorted(os.listdir(os.path.join(work, "runs"))) != [".lock"]:
        refuse("work", "the work folder is not fresh (it holds %s); prepare needs an empty work folder" %
               ", ".join((leftovers or ["runs/ content"])[:5]))
    record = {"stage": "prepare", "started_utc": utc_now()}
    try:
        result = _prepare(args, method, work, frozen_mode, toolchain, record)
    except Exception as exc:
        # The same scrubber as run and results (the work and kit folders, both spellings of home, cargo's home
        # and the crate sources), for the message REFUSED.json keeps and main prints.
        scrub = path_scrubber(work)
        r = exc if isinstance(exc, Refusal) else Refusal("internal", "%s: %s" % (exc.__class__.__name__, exc))
        r.message = scrub(r.message)
        write_json(os.path.join(work, "REFUSED.json"), {"stage": "prepare", "code": r.code, "message": r.message,
                                                      "started_utc": record["started_utc"], "refused_utc": utc_now()})
        raise r
    finally:
        os.close(lock)
    return result


def _prepare(args, method, work, frozen_mode, toolchain, record):
    # 1. Start.
    check_environment(method, frozen_mode)
    fixture_run_limits(method)
    home_dir = cargo_home()
    env = child_env(method, frozen_mode, home_dir)
    record["mode"] = {"cargo_flag": "--frozen" if frozen_mode else "--locked", "offline": frozen_mode}
    record["toolchain"] = toolchain
    plant_name = getattr(args, "plant", None)
    base_sha = getattr(args, "base", None)
    any_toolchain = bool(getattr(args, "any_toolchain", False))
    off_pin = None
    if any_toolchain or base_sha is not None:
        off_pin = {"options": [o for o, on in (("--any-toolchain", any_toolchain), ("--base", base_sha is not None))
                               if on], "reasons": [], "toolchain": None, "frozen_lines": {}}
    toolchain_notes = [] if any_toolchain else None
    rustc_vv = check_toolchain(method, toolchain, env, toolchain_notes)
    if any_toolchain:
        off_pin["reasons"].append("--any-toolchain: the toolchain and the frozen lines are compared with method.json "
                                  "and kept here, not refused")
        off_pin["toolchain"] = {"equal_to_pin": not toolchain_notes, "differences": toolchain_notes,
                                "rustc_vV": rustc_vv}
        off_pin["reasons"].extend(toolchain_notes)
        for note in toolchain_notes:
            print("off-pin: " + note)
    record["host_line"] = host_line(rustc_vv)
    record["child_environment"] = sorted(env)
    # 2. Kit files.
    record["kit_files"] = check_kit_files(method)
    plant_data = None
    if plant_name is not None:
        plant_data, record["plant"] = read_plant_patch(method, plant_name)
    set_name, sides = load_commits(args.commits)
    record["inputs"] = {"compare.py": sha256_file(os.path.realpath(__file__)), "method.json": sha256_file(METHOD_PATH),
                        "commits file": sha256_file(args.commits)}
    record["commit_set"] = set_name
    planted_sides = plant_sides(method, plant_name, sides) if plant_name is not None else []
    repo = os.path.realpath(args.repo)
    if not os.path.isdir(repo):
        refuse("input", "the --repo path is missing or not a folder")
    git_env = git_child_env(os.environ)
    if base_sha is not None:
        git = shutil.which("git", path=git_env.get("PATH"))
        if git is None:
            refuse("program", "git not found on PATH")
        code, _ = run_capture([git, "cat-file", "-e", base_sha + "^{commit}"], repo, git_env, 120, "git cat-file")
        if code != 0:
            refuse("base", "--base %s is not a commit the repository holds" % base_sha)
        record["base"] = {"side": sides[0]["name"], "pinned": sides[0]["commit"], "used": base_sha}
        sides = [{"name": sides[0]["name"], "commit": base_sha}] + sides[1:]
        off_pin["reasons"].append("--base: side %s is built from commit %s instead of the commits file's %s" % (
            record["base"]["side"], base_sha, record["base"]["pinned"]))
    record["sides"] = sides
    if off_pin is not None:
        record["off_pin"] = off_pin
    relaxed = set(s["name"] for s in sides) if any_toolchain else set(
        [sides[0]["name"]] if base_sha is not None else [])
    frozen_set = None
    if not args.freeze_lines:
        frozen_set = method.get("frozen_lines", {}).get(set_name)
        if not frozen_set:
            message = ("method.json holds no frozen lines for commit set %s; run with --freeze-lines first and have "
                       "the lines reviewed" % set_name)
            if relaxed != set(s["name"] for s in sides):
                refuse("flags-mismatch", message)
            off_pin["reasons"].append("frozen lines: " + message)
            frozen_set = {}
        for s in sides:
            if s["name"] not in frozen_set:
                message = "method.json holds no frozen lines for side %s of set %s" % (s["name"], set_name)
                if s["name"] not in relaxed:
                    refuse("flags-mismatch", message)
                off_pin["reasons"].append("frozen lines: " + message)
    # 3. Trees.
    os.makedirs(os.path.join(work, "records"))
    os.makedirs(os.path.join(work, "logs"))
    trees = {}
    for s in sides:
        name, commit = s["name"], s["commit"]
        data = archive_side(repo, commit, git_env)
        tree = os.path.join(work, name)
        os.makedirs(tree)
        expected = unpack(data, commit, tree)
        check_archive_blobs(name, commit, tree, expected, commit_blobs(repo, commit, git_env))
        for rel, entry in sorted(method["kit_files"].items()):
            dest = entry["path"]
            if dest in expected:
                refuse("tree-added", "side %s: the archive already holds the kit path %s" % (name, dest))
            full = os.path.join(tree, dest)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(os.path.join(KIT, rel), "rb") as src, open(full, "xb") as dst:
                dst.write(src.read())
            expected[dest] = entry["sha256"]
        listing_path = os.path.join(work, "records", name + ".tree.json")
        write_json(listing_path, dict(sorted(expected.items())))
        trees[name] = {"commit": commit, "archive_sha256": sha256_bytes(data), "files": len(expected),
                       "listing": os.path.relpath(listing_path, work), "listing_sha256": sha256_file(listing_path)}
        trees[name]["tree_check_before"] = tree_check(name, tree, expected, "before build")
        if name in planted_sides:
            unpatched_sha = trees[name]["listing_sha256"]
            expected = apply_plant(work, name, tree, expected, plant_data, record["plant"], git_env)
            write_json(listing_path, dict(sorted(expected.items())))
            trees[name]["listing_sha256"] = sha256_file(listing_path)
            trees[name]["planted"] = {"plant": plant_name, "unpatched_listing_sha256": unpatched_sha,
                                      "note": "the listing is the patched one; the post-build tree check and check "
                                              "use it"}
        trees[name]["_expected"] = expected
        trees[name]["cargo_config"] = cargo_config_check(work, os.path.join(tree, "rust"), home_dir, method)
    # 4. Lock and profile.
    for s in sides:
        for rel in ("rust/Cargo.toml", "rust/Cargo.lock", "rust/%s/Cargo.toml" % method["build"]["package"]):
            if rel not in trees[s["name"]]["_expected"]:
                refuse("manifest", "side %s has no %s; compare.py builds only a locked workspace" % (s["name"], rel))
    base = sides[0]["name"]
    base_lock = read_text(os.path.join(work, base, "rust", "Cargo.lock"))
    base_manifest = read_bytes(os.path.join(work, base, "rust", "Cargo.toml"))
    locks, profiles = {}, {}
    for s in sides[1:]:
        diffs = lock_compare(base_lock, read_text(os.path.join(work, s["name"], "rust", "Cargo.lock")))
        locks[s["name"]] = {"equal": not diffs, "differences": diffs}
        profiles[s["name"]] = profile_check(base, base_manifest, s["name"], read_bytes(
            os.path.join(work, s["name"], "rust", "Cargo.toml")))
    record["locks"] = {"base": base, "per_side": locks, "locks_equal": all(v["equal"] for v in locks.values()),
                       "mark": None if all(v["equal"] for v in locks.values()) else "locks differ"}
    if record["locks"]["mark"]:
        for name, v in locks.items():
            if not v["equal"]:
                print("locks differ: side %s against %s: %s" % (name, base, "; ".join(v["differences"][:20])))
    record["profile"] = profile_record(base, base_manifest, profiles)
    # 5. Builds.
    b = method["build"]
    cargo = shutil.which("cargo", path=env.get("PATH"))
    if cargo is None:
        refuse("program", "cargo not found on PATH")
    build_env = dict(env)
    build_env["RUSTFLAGS"] = b["rustflags"]
    mode_flag = record["mode"]["cargo_flag"]
    record["commands"] = {}
    crates_roots = None
    logs = {}
    for s in sides:
        name = s["name"]
        tree = os.path.join(work, name)
        target = os.path.join(tree, "target")
        if os.path.exists(target):
            refuse("work", "side %s: the target folder exists before the build" % name)
        cfg = trees[name]["cargo_config"]
        crates_roots = crate_roots(home_dir, cfg["cargo_home_config_sha256"])
        norm_text = text_normalizer(work, tree, target, crates_roots, home_dir)
        argv_build = ["cargo", "+" + toolchain, "build", "--release", mode_flag, "-v", "--target-dir", target,
                      "-p", b["package"]]
        for ex in b["examples"]:
            argv_build += ["--example", ex]
        argv_test = ["cargo", "+" + toolchain, "test", "--release", mode_flag, "-v", "--target-dir", target,
                     "-p", b["package"]]
        for t in b["tests"]:
            argv_test += ["--test", t]
        argv_test.append("--no-run")
        record["commands"][name] = [[norm_text(a) for a in argv_build], [norm_text(a) for a in argv_test]]
        logs[name] = []
        for label, argv in (("build", argv_build), ("test", argv_test)):
            code, out = run_capture([cargo] + argv[1:], os.path.join(tree, "rust"), build_env, b["timeout_s"],
                                    "side %s: cargo %s" % (name, label))
            text = out.decode("utf-8", "replace")
            logs[name].append(text)
            log_path = os.path.join(work, "logs", "%s.%s.log" % (name, label))
            with open(log_path, "w", encoding="utf-8", newline="\n") as fh:
                fh.write(norm_text(text))
            if code != 0:
                errors = [l for l in norm_text(text).splitlines() if l.startswith("error")][:3]
                refuse("build", "side %s: cargo %s failed (exit %d); see logs/%s.%s.log: %s" % (
                    name, label, code, name, label, " | ".join(errors)[:300]))
            downloads = [l for l in text.splitlines()
                         if re.match(r"^\s*(Downloading|Downloaded|Updating|Fetching|Locking)\b", l)]
            if downloads and frozen_mode:
                refuse("build", "side %s: cargo %s printed %d download or update line(s) in an offline run" % (
                    name, label, len(downloads)))
        trees[name]["tree_check_after"] = tree_check(name, tree, trees[name]["_expected"], "after build")
    # 6. Effective flags.
    allow = method["allowlists"]
    manifests = {}
    units_by_side = {}
    stats = {}
    for s in sides:
        name = s["name"]
        tree = os.path.join(work, name)
        target = os.path.join(tree, "target")
        lints = lint_flags([read_text(os.path.join(tree, "rust", "Cargo.toml")),
                            read_text(os.path.join(tree, "rust", b["package"], "Cargo.toml"))])
        manifests[name] = sorted(lints)
        normalizer = Normalizer(tree, target, crates_roots)
        units, st = effective_flags(name, logs[name], normalizer, target, allow, lints)
        units_by_side[name] = units
        stats[name] = st
    # Registry dependencies: the same -C metadata on every side.
    meta = {}
    for name, units in units_by_side.items():
        for key, e in units.items():
            if not e["member"]:
                group = "%s features=%s" % (key, ",".join(e["features"]))
                meta.setdefault(group, {})[name] = e["metadata"]
    for key, per in sorted(meta.items()):
        if len(set(per.values())) > 1:
            refuse("flags", "registry unit %s has different -C metadata across sides: %s" % (key, json.dumps(per)))
    members = {}
    for name, units in units_by_side.items():
        members[name] = {k: e["metadata"] for k, e in units.items() if e["member"]}
    record["effective_flags"] = {"per_side": stats, "lint_flags": manifests, "member_metadata": members,
                                 "registry_units_compared": len(meta)}
    frozen_out = {name: {k: {"kind": e["kind"], "line": e["line"]} for k, e in units.items()}
                  for name, units in units_by_side.items()}
    if args.freeze_lines:
        draft = json.loads(json.dumps(method))
        draft.setdefault("frozen_lines", {})[set_name] = frozen_out
        write_json(os.path.join(work, "method.draft.json"), draft)
        record["effective_flags"]["frozen"] = "written to method.draft.json for review"
    else:
        kept = 0
        remaps = {}
        for name, units in frozen_out.items():
            if name in relaxed:
                diffs, remap = frozen_side_differences(name, units, frozen_set.get(name, {}), not frozen_mode)
                off_pin["frozen_lines"][name] = {"differences": len(diffs), "first": [m for _, m in diffs[:10]]}
                kept += len(diffs)
                if diffs:
                    off_pin["reasons"].append("frozen lines: side %s differs from method.json in %d place(s); the "
                                              "first: %s" % (name, len(diffs), diffs[0][1]))
                    print("off-pin: side %s: %d difference(s) from method.json's frozen lines" % (name, len(diffs)))
            else:
                remap = check_frozen_side(name, units, frozen_set[name], not frozen_mode)
            if remap is not None:
                remaps[name] = remap
        record["effective_flags"]["frozen"] = ("every unit equals method.json token by token" if not kept else
                                               "off-pin: %d difference(s) from method.json kept in off_pin" % kept)
        if not frozen_mode:
            # --locked only: each side's map size (pairs whose hashes differ); run and results mark every line
            # "hashes remapped" when a size is not zero. A side whose map could not be built has no entry.
            record["hash_remap"] = {"per_side": remaps}
            if any(r["size"] for r in remaps.values()):
                record["effective_flags"]["frozen"] += (" after the hash remap (sizes %s)" % ", ".join(
                    "%s %d" % (n, r["size"]) for n, r in sorted(remaps.items())))
    # 7. Fixtures.
    rows_path = os.path.join(work, "fixtures", "rows.tsv")
    os.makedirs(os.path.dirname(rows_path))
    with open(rows_path, "w", encoding="utf-8", newline="\n") as fh:
        fh.write("".join("%s\t%s\t%d\n" % (k, sh, n) for k, sh, n in method["fixture_rows"]))
    fixtures = {"rows": os.path.relpath(rows_path, work), "rows_sha256": sha256_file(rows_path), "per_side": {}}
    binaries = {}
    for s in sides:
        name = s["name"]
        target = os.path.join(work, name, "target")
        bins = {}
        for ex in b["examples"]:
            bins[ex] = os.path.join(target, "release", "examples", ex)
        for t in b["tests"]:
            cands = [k for k, e in units_by_side[name].items()
                     if e["kind"] == "target" and k.startswith(t + " ") and " test " in k]
            if len(cands) != 1:
                refuse("build", "side %s: cannot find the one %s test unit" % (name, t))
            line = units_by_side[name][cands[0]]["line"]
            extra = [x for x in line if x.startswith("extra-filename=")][0].split("=", 1)[1]
            bins[t] = os.path.join(target, "release", "deps", t + extra)
        binaries[name] = {}
        for prog, path in bins.items():
            if not os.path.isfile(path):
                refuse("build", "side %s: built program %s is missing" % (name, prog))
            binaries[name][prog] = {"path": os.path.relpath(path, work), "sha256": sha256_file(path)}
        out_dir = os.path.join(work, "fixtures", name)
        fixtures["per_side"][name] = run_fixtures(name, bins["kit_fixtures"], rows_path, out_dir, work,
                                                  fixture_run_limits(method))
    fixtures["ok"] = True
    # 8. Record.
    for name in trees:
        del trees[name]["_expected"]
    record["trees"] = trees
    record["binaries"] = binaries
    record["fixtures"] = fixtures
    record["units"] = frozen_out
    record["finished_utc"] = utc_now()
    write_json(os.path.join(work, "prepare.json"), record)
    print("prepare: set %s, sides %s, toolchain %s (%s), %s" % (
        set_name, ", ".join(s["name"] for s in sides), toolchain, rustc_version(rustc_vv), mode_flag))
    for s in sides:
        name = s["name"]
        print("  %s: %d files, %d units (%d rustc lines), fixtures %d ok, %s" % (
            name, trees[name]["files"], len(frozen_out[name]), stats[name]["rustc_lines"],
            fixtures["per_side"][name]["files"],
            ", ".join("%s %s" % (p, v["sha256"][:12]) for p, v in sorted(binaries[name].items()))))
    h = record["host_line"]
    print("  host: %s; %s CPUs online (%s); kernel %s; %s; %s; THP %s; overcommit %s" % (
        h["cpu_model"], h["online_cpus"], h["affinity"], h["kernel_release"], h["distribution"], h["glibc"],
        h["thp_enabled"], h["overcommit_memory"]))
    print("  locks %s; release profile equal; effective flags: %s" % (
        "equal" if record["locks"]["locks_equal"] else "DIFFER", record["effective_flags"]["frozen"]))
    if record.get("plant") is not None:
        p = record["plant"]
        print("  planted %s: patch %s (sha256 %s) on %s; main not patched; run and results mark every line "
              "\"planted %s\"" % (p["name"], p["patch"], p["patch_sha256"][:16], ", ".join(
                  "%s %s" % (side, " ".join("%s %s" % (rel, d["after"][:12]) for rel, d in sorted(e["files"].items())))
                  for side, e in sorted(p["sides"].items())), p["name"]))
    if record.get("off_pin") is not None:
        print("  off-pin (%s): run and results mark every line \"off-pin\"" % ", ".join(record["off_pin"]["options"]))
    print("  wrote prepare.json" + (" and method.draft.json" if args.freeze_lines else ""))
    return 0


# ---------------------------------------------------------------------------------------------------------------
# check


def load_prepared(work):
    """The first half of check, shared with run: refuse a refused folder, then read prepare's record."""
    if os.path.exists(os.path.join(work, "REFUSED.json")):
        refuse("work", "the work folder holds REFUSED.json; prepare refused there")
    return load_json(os.path.join(work, "prepare.json"), "prepare.json")


def check_prepared(work, record):
    """The second half of check, shared with run: every side tree and every built program against the record."""
    for name, t in sorted(record["trees"].items()):
        listing_path = os.path.join(work, t["listing"])
        if sha256_file_or_none(listing_path) != t["listing_sha256"]:
            refuse("tree-changed", "side %s: its recorded tree listing is missing or changed" % name)
        expected = load_json(listing_path, "a tree listing")
        tree_check(name, os.path.join(work, name), expected, "check")
    for name, bins in sorted(record["binaries"].items()):
        for prog, b in sorted(bins.items()):
            path = os.path.join(work, b["path"])
            if sha256_file_or_none(path) != b["sha256"]:
                refuse("binary", "side %s: built program %s is missing, unreadable or changed since prepare" % (
                    name, prog))


def run_host_line(record, read=None):
    """The host line run records: a read of host_line with prepare's kept rustc -vV lines, and each built program's
    SHA-256 from prepare.json. `read` replaces host_line in the kit's own tests only."""
    host = (read or host_line)(record.get("host_line", {}).get("rustc_vV"))
    host["binaries"] = {s: {p: b["sha256"] for p, b in sorted(bins.items())}
                        for s, bins in sorted(record["binaries"].items())}
    return host


def host_line_changes(prep_host, host):
    """Every field of a host line read that differs from prepare's, as {field: {"prepare": value, "now": value}}, in
    the read's field order. Only fields prepare recorded are compared (not the programs' digests)."""
    return {k: {"prepare": prep_host[k], "now": v} for k, v in host.items() if k in prep_host and v != prep_host[k]}


def check(args, hooks=None):
    """The check stage. `hooks` is for the kit's own tests only (a host line reader); the command line never sets
    it."""
    hooks = hooks or {}
    work = os.path.realpath(args.work)
    if not os.path.isdir(work):
        refuse("work", "the work folder does not exist")
    lock = take_lock(work)
    try:
        record = load_prepared(work)
        check_prepared(work, record)
    finally:
        os.close(lock)
    print("check: %d side tree(s) and %d program(s) equal prepare's record" % (
        len(record["trees"]), sum(len(v) for v in record["binaries"].values())))
    # The host line now (spec: Calibration, Host line before a launch), printed as one JSON line, and every field that
    # differs from prepare's. A difference does not refuse: check checks trees and programs.
    host = run_host_line(record, hooks.get("host_line"))
    changes = host_line_changes(record.get("host_line", {}), host)
    print("host_line_json: " + json.dumps(host))
    print("host_line_changed_since_prepare: " + json.dumps(sorted(k for k in changes if k != "rustc_vV")))
    for key, c in changes.items():
        print("host_line_differs: %s: prepare %s; now %s" % (key, json.dumps(c["prepare"]), json.dumps(c["now"])))
    return 0


# ---------------------------------------------------------------------------------------------------------------
# run: rows, order, processes, values, record

RUN_SIDES = ("main", "pr1", "pr2")
RUN_PARTS = ("timing", "small", "fault")
RUN_LABEL = re.compile(r"^[a-z0-9][a-z0-9-]{0,31}$")
ROW_SHAPE = re.compile(r"^[a-z][a-z0-9-]{0,31}$")
ROW_N = re.compile(r"^(0|[1-9][0-9]{0,8})$")
FAILED_EXIT = 3
STOPPED_EXIT = 4
OUTPUT_CAP = 16 << 20
CANON_VALUE = re.compile(r"^(0|[1-9][0-9]{0,15}):([0-9a-f]{16})$")


def run_method(method):
    rm = method.get("run")
    if not isinstance(rm, dict) or rm.get("format") != 1:
        refuse("method", "method.json holds no run section of format 1; compare.py cannot time without it")
    return rm


def resolve_rows(text, rm):
    """`--rows headline` means the kit's rows.headline.tsv, refused while it does not exist; anything else is a path."""
    if text != "headline":
        return text
    path = os.path.join(KIT, rm["headline_rows_file"])
    if not os.path.isfile(path):
        refuse("rows", "--rows headline means the kit's %s, which does not exist (it is written before the headline "
               "run, with that run's predictions)" % rm["headline_rows_file"])
    return path


def canonical_expected(rows, method):
    """method.json's canonical result (len, fnv) per timing row, or a refusal naming the first row without one: every
    timing process is compared with it, so a row without one cannot run."""
    table = method.get("canonical")
    if not isinstance(table, dict):
        refuse("canonical", "method.json holds no canonical results; compare.py cannot check timing rows without them")
    out = {}
    for row in rows:
        if row["part"] != "timing":
            continue
        m = CANON_VALUE.match(table.get(row["name"]) if isinstance(table.get(row["name"]), str) else "")
        if not m:
            refuse("canonical", "method.json holds no canonical result of the form <len>:<fnv> for timing row %s"
                   % row["name"])
        out[row["name"]] = (int(m.group(1)), m.group(2))
    return out


def is_exponential(rm, shape, n):
    return any(shape == name and n > limit for name, limit in rm["main_exponential_above"])


def below_unit(rm, row):
    return row["part"] == "timing" and [row["shape"], row["n"]] in [list(x) for x in rm["below_recorded_unit"]]


def parse_sides(text):
    """The sides of a row: a comma-separated subset of main,pr1,pr2 in that order with at least two members."""
    names = text.split(",")
    if len(names) < 2 or len(set(names)) != len(names) or any(n not in RUN_SIDES for n in names):
        return None
    if [RUN_SIDES.index(n) for n in names] != sorted(RUN_SIDES.index(n) for n in names):
        return None
    return tuple(names)


def read_rows(path, method):
    """Every row of a rows file, or a refusal naming the first line it cannot accept."""
    rm = run_method(method)
    if os.path.exists(path) and not os.path.isfile(path):
        refuse("rows", "cannot read the rows file: not a regular file")
    try:
        with open(path, "rb") as fh:
            data = fh.read()
    except OSError as exc:
        refuse("rows", "cannot read the rows file: %s" % exc.__class__.__name__)
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        refuse("rows", "the rows file is not UTF-8 text")
    if not text.endswith("\n"):
        refuse("rows", "the rows file must end with a newline")
    fixtures = set((k, s, n) for k, s, n in method["fixture_rows"])
    kinds = rm["fixture_kinds"]
    rows, seen = [], set()
    for i, line in enumerate(text[:-1].split("\n"), 1):
        f = line.split("\t")
        if len(f) != 4:
            refuse("rows", "rows file line %d: expected four tab-separated fields <part> <shape> <n> <sides>" % i)
        part, shape, n_text, sides_text = f
        if part not in RUN_PARTS:
            refuse("rows", "rows file line %d: part %s is not timing, small or fault" % (i, json.dumps(part)[:24]))
        if not ROW_SHAPE.match(shape) and not (part == "small" and shape == rm["small"]["row_shape"]):
            refuse("rows", "rows file line %d: shape %s is not a shape name" % (i, json.dumps(shape)[:40]))
        if not ROW_N.match(n_text):
            refuse("rows", "rows file line %d: size %s is not a whole number" % (i, json.dumps(n_text)[:24]))
        n = int(n_text)
        sides = parse_sides(sides_text)
        if sides is None:
            refuse("rows", "rows file line %d: sides %s is not a comma-separated subset of main,pr1,pr2 in that "
                   "order with at least two members" % (i, json.dumps(sides_text)[:40]))
        if part == "small":
            if (shape, n) != (rm["small"]["row_shape"], 0):
                refuse("rows", "rows file line %d: the small row is %s 0 (one process runs every small input)"
                       % (i, rm["small"]["row_shape"]))
        elif (kinds[part], shape, n) not in fixtures:
            refuse("rows", "rows file line %d: %s %s %d is not in method.json's fixture rows" % (i, part, shape, n))
        if "main" in sides and part != "small":
            for name, limit in rm["main_exponential_above"]:
                if shape == name and n > limit:
                    refuse("rows", "rows file line %d: main is exponential on %s above %d; list the PR sides "
                           "only" % (i, name, limit))
        key = (part, shape, n)
        if key in seen:
            refuse("rows", "rows file line %d repeats %s %s %d" % (i, part, shape, n))
        seen.add(key)
        rows.append({"part": part, "shape": shape, "n": n, "sides": list(sides), "name": "%s %d" % (shape, n),
                     "line": i})
    if not rows:
        refuse("rows", "the rows file holds no rows")
    if sum(1 for r in rows if r["part"] == "small") > 1:
        refuse("rows", "the rows file holds more than one small row")
    return rows, sha256_bytes(data)


def side_order(sides, k, r):
    """The order of round r of invocation k (Method). Three builds B: rot(B_k, (k - 1 + r - 1) mod 3), with B_k
    reversed in even invocations. Two builds: the rows file's order when k + r is even, reversed otherwise."""
    sides = list(sides)
    if len(sides) == 3:
        b = sides if k % 2 == 1 else list(reversed(sides))
        j = (k - 1 + r - 1) % 3
        return b[j:] + b[:j]
    if len(sides) == 2:
        return sides if (k + r) % 2 == 0 else [sides[1], sides[0]]
    raise ValueError("a row has two or three sides")


def plan_launches(rows, parts, start, invocations, rounds):
    """Every launch in run order, nested as the published runs' runner nested them; ("wait", k) marks a load
    wait."""
    timing = [r for r in rows if r["part"] == "timing"] if "timing" in parts else []
    small = [r for r in rows if r["part"] == "small"] if "small" in parts else []
    fault = [r for r in rows if r["part"] == "fault"] if "fault" in parts else []
    plan = []
    if timing or small:
        for k in range(start, start + invocations):
            plan.append(("wait", k))
            for part, part_rows in (("timing", timing), ("small", small)):
                for r in range(1, rounds + 1):
                    for row in part_rows:
                        for pos, side in enumerate(side_order(row["sides"], k, r), 1):
                            plan.append((part, row, side, k, r, pos))
    if fault:
        if not (timing or small):
            plan.append(("wait", None))
        for r in range(1, rounds + 1):
            for row in fault:
                for pos, side in enumerate(side_order(row["sides"], start, r), 1):
                    plan.append(("fault", row, side, None, r, pos))
    return plan


def round_ends(plan):
    """For each plan entry, True when it is the last planned launch of its round of a part: one (part, invocation,
    round) group of plan_launches. The host line is read after it, whether or not a stopped row skipped it."""
    ends = []
    for i, e in enumerate(plan):
        if e[0] == "wait":
            ends.append(False)
            continue
        nxt = plan[i + 1] if i + 1 < len(plan) else None
        ends.append(nxt is None or nxt[0] == "wait" or (nxt[0], nxt[3], nxt[4]) != (e[0], e[3], e[4]))
    return ends


def round_place(entry):
    """The place of a round's host line read: `<part> <invocation> <round>`, with `-` as the fault part's
    invocation."""
    return "%s %s %d" % (entry[0], "-" if entry[3] is None else entry[3], entry[4])


def changed_since_prepare(reads):
    """Every host-line field other than the rustc -vV lines that differed from prepare's at any read, sorted."""
    return sorted(set(k for r in reads for k in r["differs"] if k != "rustc_vV"))


def load_wait(read, sleep, limit, every, longest):
    """While the one-minute load is above limit, wait `every` seconds and read it again, for at most `longest`."""
    readings = [read()]
    waited = 0
    while readings[-1] > limit and waited + every <= longest:
        sleep(every)
        waited += every
        readings.append(read())
    return {"readings": readings, "waited_s": waited, "still_above": readings[-1] > limit}


def parse_cpus(text):
    cpus = set()
    for part in text.split(","):
        m = re.match(r"^(\d{1,4})(?:-(\d{1,4}))?$", part)
        if not m:
            refuse("args", "--pin-cpus takes CPU numbers and ranges such as 2,4-5")
        a, b = int(m.group(1)), int(m.group(2) if m.group(2) is not None else m.group(1))
        if b < a:
            refuse("args", "--pin-cpus range %s runs backwards" % part)
        cpus.update(range(a, b + 1))
    allowed = os.sched_getaffinity(0)
    if not cpus <= allowed:
        refuse("args", "--pin-cpus names CPUs outside this process's affinity (%s)" % _ranges(sorted(allowed)))
    return sorted(cpus)


def _child_setup(rlimit_as, cpus, persona=None):
    def setup():
        resource.setrlimit(resource.RLIMIT_AS, (rlimit_as, rlimit_as))
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        if cpus is not None:
            os.sched_setaffinity(0, cpus)
        if persona is not None:
            persona()
    return setup


def personality_adder(bit):
    """A function for the child, after fork and before exec, that adds `bit` to its personality and keeps the other
    persona bits: the C library's personality(2) through ctypes, resolved here in the parent so the child only calls
    it. personality(0xffffffff) reads the persona without changing it."""
    import ctypes
    libc = ctypes.CDLL(None, use_errno=True)
    fn = libc.personality
    fn.argtypes = [ctypes.c_ulong]
    fn.restype = ctypes.c_int

    def add():
        current = fn(0xffffffff)
        if current == -1:
            raise OSError(ctypes.get_errno(), "personality(0xffffffff) failed")
        if fn((current & 0xffffffff) | bit) == -1:
            raise OSError(ctypes.get_errno(), "personality could not add ADDR_NO_RANDOMIZE")
    return add


def _resident_kib():
    text = _read_first("/proc/self/statm")
    try:
        return int(text.split()[1]) * os.sysconf("SC_PAGE_SIZE") // 1024
    except (AttributeError, IndexError, ValueError):
        return None


def _exit_of(status):
    if os.WIFSIGNALED(status):
        return None, os.WTERMSIG(status)
    if os.WIFEXITED(status):
        return os.WEXITSTATUS(status), None
    return None, None


def run_process(argv, cwd, env, timeout, rlimit_as, cpus=None, scratch=None, persona=None):
    """Run one program and wait for it. stdin is /dev/null and the output goes to unnamed files; the child gets its
    limits (and affinity) before exec and its own session; a timer kills its process group at the timeout. The
    parent blocks in waitid without reaping, so the timer can never signal a reused pid, then reaps with wait4 for
    ru_minflt and ru_maxrss."""
    out = tempfile.TemporaryFile(dir=scratch)
    err = tempfile.TemporaryFile(dir=scratch)
    try:
        t0 = time.monotonic()
        try:
            proc = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                    preexec_fn=_child_setup(rlimit_as, cpus, persona), start_new_session=True,
                                    close_fds=True)
        except OSError as exc:
            return {"started": False, "error": "%s (%s)" % (exc.__class__.__name__,
                                                            errno.errorcode.get(exc.errno, exc.errno))}
        state = {"exited": False, "timed_out": False}
        guard = threading.Lock()

        def on_timeout():
            with guard:
                if not state["exited"]:
                    state["timed_out"] = True
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except OSError:
                        pass
        timer = threading.Timer(timeout, on_timeout)
        timer.daemon = True
        timer.start()
        interrupted = False
        try:
            os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOWAIT)
        except KeyboardInterrupt:
            interrupted = True
        with guard:
            state["exited"] = True
        timer.cancel()
        timer.join()
        try:
            os.killpg(proc.pid, signal.SIGKILL)  # anything the program left in its group; the child is a zombie
        except OSError:
            pass
        _, status, ru = os.wait4(proc.pid, 0)
        wall = time.monotonic() - t0
        code, sig = _exit_of(status)
        proc.returncode = code if code is not None else -(sig or 0)
        if interrupted:
            raise KeyboardInterrupt()
        out.seek(0)
        err.seek(0)
        stdout, stderr = out.read(OUTPUT_CAP + 1), err.read(OUTPUT_CAP + 1)
    finally:
        out.close()
        err.close()
    return {"started": True, "exit": code, "signal": sig, "timed_out": state["timed_out"], "wall_s": round(wall, 6),
            "ru_minflt": ru.ru_minflt, "ru_maxrss_kib": ru.ru_maxrss, "stdout": stdout, "stderr": stderr,
            "too_long": len(stdout) > OUTPUT_CAP or len(stderr) > OUTPUT_CAP}


VTIME = re.compile(r"\nVTIME (\S+) (\d+) median_ms (\d+\.\d{3}) drop_ms (\d+\.\d{3}) canon_len (\d+) "
                   r"canon_fnv ([0-9a-f]{16}) head (.*)\n", re.DOTALL)
RAW_LINE = re.compile(r"^(?:test kit_small_print \.\.\. )?RAW (\S+) (\S+) \[([^\[\]]*)\]$")
FLOAT_TEXT = re.compile(r"^\d+(?:\.\d+)?(?:e-?\d+)?$")
TEST_OK = re.compile(r"^test result: ok\. 1 passed; 0 failed; ")
FAULT_HEAD = re.compile(r"^init_ns=\d+ teardown_ns=\d+$")
FAULT_CALL = re.compile(r"^call=(\d+) validate_ns=\d+ cleanup_ns=\d+ lifecycle_ns=\d+ worker_fault_delta=(-?\d+)$")
FAULT_ERR = re.compile(r"^validations=(\d+) cleanups=(\d+) server_defs=\d+ slots=30$")


def parse_timing(stdout, row):
    """kit_time vtime prints one blank line and the VTIME line. Its head field is the first 40 characters of the
    canonical text, which may hold a newline, so the pattern spans lines; the head is shown, not compared:
    canon_len and canon_fnv carry the identity check, and the program printing it is checked by digest."""
    m = VTIME.fullmatch(stdout)
    if not m:
        return None, "kit_time output is not one VTIME line"
    if m.group(1) != row["shape"] or int(m.group(2)) != row["n"]:
        return None, "kit_time printed the VTIME line of another row (%s %s)" % (m.group(1)[:40], m.group(2)[:12])
    if len(m.group(7)) > 40:
        return None, "kit_time's head field is longer than 40 characters"
    return {"median_ms": float(m.group(3)), "drop_ms": float(m.group(4)), "canon_len": int(m.group(5)),
            "canon_fnv": m.group(6), "head": m.group(7)}, None


def parse_small(stdout, rm):
    """kit_small prints a RAW line of 7 samples per input and metric, and libtest's one-passed result line."""
    s = rm["small"]
    want = set((i, m) for i in s["inputs"] for m in s["metrics"])
    got, ok_line = {}, False
    for line in stdout.split("\n"):
        if TEST_OK.match(line):
            ok_line = True
        if "RAW " not in line:
            continue
        m = RAW_LINE.match(line)
        if not m:
            return None, "a RAW line of kit_small does not parse"
        key = (m.group(1), m.group(2))
        if key not in want or key in got:
            return None, "kit_small printed an unknown or repeated RAW line (%s %s)" % (key[0][:30], key[1][:30])
        texts = m.group(3).split(", ")
        if len(texts) != s["samples"] or not all(FLOAT_TEXT.match(t) for t in texts):
            return None, "a RAW line of kit_small does not hold %d plain numbers" % s["samples"]
        values = [float(t) for t in texts]
        if not all(math.isfinite(v) for v in values):
            return None, "a RAW line of kit_small holds a number that is not finite"
        got[key] = values
    if set(got) != want:
        return None, "kit_small printed %d of the %d RAW lines" % (len(got), len(want))
    if not ok_line:
        return None, "kit_small printed no 'test result: ok. 1 passed; 0 failed;' line"
    out = {}
    for i in s["inputs"]:
        for metric in s["metrics"]:
            samples = got[(i, metric)]
            out["%s %s" % (i, metric)] = {"samples": samples, "value": sorted(samples)[s["element"]]}
    return out, None


def parse_fault(stdout, stderr, rm):
    """kit_faults faults prints the init and teardown line and one line per call; stderr holds the counts line."""
    calls = rm["fault"]["calls"]
    lines = stdout.split("\n")
    if lines[-1] != "" or len(lines) != calls + 2 or not FAULT_HEAD.match(lines[0]):
        return None, "kit_faults output is not the init line and %d call lines" % calls
    deltas = []
    for i, line in enumerate(lines[1:-1], 1):
        m = FAULT_CALL.match(line)
        if not m or int(m.group(1)) != i:
            return None, "kit_faults call line %d does not parse" % i
        deltas.append(int(m.group(2)))
    counts = [FAULT_ERR.match(l) for l in stderr.split("\n")]
    counts = [m for m in counts if m]
    if len(counts) != 1 or (int(counts[0].group(1)), int(counts[0].group(2))) != (calls, calls):
        return None, "kit_faults printed no 'validations=%d cleanups=%d' line" % (calls, calls)
    a, b = rm["fault"]["statistic_calls"]
    stat = deltas[a - 1:b]
    rest = deltas[2:]
    return {"deltas": deltas, "mean_2_30": sum(stat) / len(stat), "call_1": deltas[0], "call_2": deltas[1],
            "mean_3_30": sum(rest) / len(rest)}, None


def quiet_mark(values, limit):
    lo, hi = min(values), max(values)
    return "Q" if lo > 0 and hi / lo <= limit else "NQ"


def _ratio(a, b):
    return a / b if b > 0 else None


def summarize_rows(entries, sides, invocations, rounds, quiet_limit):
    """Per invocation: the process values per build in round order, the invocation value (median of the build's
    round values), each listed PR over main and Q/NQ on main's values; then the medians across invocations."""
    out = {"invocations": [], "median": None}
    complete = []
    for k in invocations:
        per = {}
        for side in sides:
            vals = [entries.get((side, k, r)) for r in range(1, rounds + 1)]
            per[side] = vals
        inv = {"invocation": k, "process_values": per, "values": None, "ratios": None, "quiet": None}
        if all(v is not None for vals in per.values() for v in vals):
            inv["values"] = {s: statistics.median(v) for s, v in per.items()}
            if "main" in sides:
                inv["ratios"] = {s: _ratio(inv["values"][s], inv["values"]["main"]) for s in sides if s != "main"}
                inv["quiet"] = quiet_mark(per["main"], quiet_limit)
            complete.append(inv)
        out["invocations"].append(inv)
    if complete:
        med = {"values": {s: statistics.median([c["values"][s] for c in complete]) for s in sides},
               "ratios": None, "invocations": len(complete)}
        if "main" in sides and all(r is not None for c in complete for r in c["ratios"].values()):
            med["ratios"] = {s: statistics.median([c["ratios"][s] for c in complete]) for s in sides if s != "main"}
        out["median"] = med
    return out


def heap_group_width(rm):
    h = rm["heap_groups"]
    return h["faults_per_call"] * h["calls"]


def heap_groups(counts, width):
    """Heap-state groups of one timing row and side (spec: Host line and controls). `counts` holds (ru_minflt, seq)
    per process of every invocation; sorted by count, a process joins the current group when its count is at most
    `width` above the group's smallest, else it starts a new group."""
    groups = []
    for count, seq in sorted(counts):
        if groups and count - groups[-1]["min"] <= width:
            g = groups[-1]
            g["size"] += 1
            g["max"] = count
            g["processes"].append(seq)
        else:
            groups.append({"size": 1, "min": count, "max": count, "processes": [seq]})
    return groups


def compute_results(rec, rows, rm):
    rounds = rm["rounds"]
    invs = rec["invocations_run"]
    stopped = set(s["row"] for s in rec["rows_stopped"])
    ok = [p for p in rec["processes"] if p.get("parsed") is not None]
    results = {"timing": [], "small": [], "fault": []}
    width = heap_group_width(rm)
    for row in rows:
        if row["part"] == "timing" and "timing" in rec["options"]["parts"]:
            if row["name"] in stopped:
                continue
            entries = {(p["side"], p["invocation"], p["round"]): p["parsed"]["median_ms"] for p in ok
                       if p["part"] == "timing" and p["row"] == row["name"]}
            item = {"row": row["name"], "sides": row["sides"], "below_recorded_unit": below_unit(rm, row)}
            item.update(summarize_rows(entries, row["sides"], invs, rounds, rm["quiet_ratio"]))
            if item["below_recorded_unit"]:
                for inv in item["invocations"]:
                    inv["ratios"] = None
                    inv["quiet"] = None
                item["median"] = None
            canon = set((p["parsed"]["canon_len"], p["parsed"]["canon_fnv"]) for p in ok
                        if p["part"] == "timing" and p["row"] == row["name"])
            item["canonical"] = ({"canon_len": list(canon)[0][0], "canon_fnv": list(canon)[0][1]}
                                 if len(canon) == 1 else None)
            item["heap_group_width"] = width
            item["heap_groups"] = {side: heap_groups([(p["ru_minflt"], p["seq"]) for p in ok if p["part"] == "timing"
                                                      and p["row"] == row["name"] and p["side"] == side], width)
                                   for side in row["sides"]}
            results["timing"].append(item)
        elif row["part"] == "small" and "small" in rec["options"]["parts"]:
            for i in rm["small"]["inputs"]:
                for metric in rm["small"]["metrics"]:
                    key = "%s %s" % (i, metric)
                    entries = {(p["side"], p["invocation"], p["round"]): p["parsed"][key]["value"] for p in ok
                               if p["part"] == "small"}
                    item = {"input": i, "metric": metric, "sides": row["sides"]}
                    item.update(summarize_rows(entries, row["sides"], invs, rounds, rm["quiet_ratio"]))
                    results["small"].append(item)
        elif row["part"] == "fault" and "fault" in rec["options"]["parts"]:
            item = {"row": row["name"], "sides": {}}
            for side in row["sides"]:
                procs = sorted((p for p in ok if p["part"] == "fault" and p["row"] == row["name"]
                                and p["side"] == side), key=lambda p: p["round"])
                per = [{"round": p["round"], "mean_2_30": p["parsed"]["mean_2_30"], "call_1": p["parsed"]["call_1"],
                        "call_2": p["parsed"]["call_2"], "mean_3_30": p["parsed"]["mean_3_30"]} for p in procs]
                entry = {"processes": per, "median": None, "min": None, "max": None, "spread": None,
                         "non_deterministic": None}
                if len(per) == rounds:
                    stats = [x["mean_2_30"] for x in per]
                    entry.update({"median": statistics.median(stats), "min": min(stats), "max": max(stats),
                                  "spread": max(stats) - min(stats)})
                    entry["non_deterministic"] = entry["spread"] > rm["fault"]["spread_flag"]
                item["sides"][side] = entry
            twin = [t for t in results["timing"] if t["row"] == row["name"]]
            if row["name"] in stopped:
                item["canonical"] = "the timing row of this shape and size was stopped (canonical results differ)"
            elif twin and twin[0]["canonical"] is not None:
                item["canonical"] = "equal to method.json's canonical result on the timing row's sides (%s)" % (
                    ", ".join(twin[0]["sides"]))
            else:
                item["canonical"] = "no timing row of this shape and size in this run"
            results["fault"].append(item)
    return results


def _f(v, digits):
    return "-" if v is None else "%.*f" % (digits, v)


def render_tables(rec, results, rm):
    rounds = rm["rounds"]
    L = ["# compare.py run %s" % rec["label"], ""]
    L.append("Status: %s%s. Started %s%s." % (
        rec["status"], (" (%s)" % rec["failure"]["reason"]) if rec.get("failure") else "", rec["started_utc"],
        (", ended %s" % rec["ended_utc"]) if rec.get("ended_utc") else ""))
    o = rec["options"]
    L.append("Invocations %s; %d rounds; parts %s; rows file %s (sha256 %s); %d processes." % (
        ", ".join(str(k) for k in rec["invocations_run"]) or "none", rounds, ",".join(o["parts"]),
        rec["inputs"]["rows file"]["name"], rec["inputs"]["rows file"]["sha256"][:16], len(rec["processes"])))
    L.append("Deviations: %s." % ("; ".join(rec["deviations"]) or "none"))
    L.append("Host: %s." % host_text(rec["host_line"]))
    if "host_line_reads" in rec:
        L.append("Host line changed since prepare: %s (%d read(s) of the host line between launches; each read's "
                 "differences are in run.json, host_line_reads)." % (
                     ", ".join(rec["host_line_changed_since_prepare"]) or "none", len(rec["host_line_reads"])))
    L.append("Programs: %s." % "; ".join("%s %s" % (k, v["sha256"]) for k, v in sorted(rec["programs"].items())))
    if rec.get("spawn_baseline") is not None:
        L.append(_spawn_line(rec["spawn_baseline"]))
    for w in rec["load_waits"]:
        L.append("Load wait before %s: readings %s, waited %d s%s." % (
            "invocation %d" % w["invocation"] if w["invocation"] is not None else "the fault part",
            ", ".join("%.2f" % x for x in w["readings"]), w["waited_s"],
            ", still above %s" % rm["load_wait"]["limit"] if w["still_above"] else ""))
    if rec["status"] != "finished":
        L += ["", "This run did not finish: the tables hold only the processes that ended before it stopped."]
    if results["timing"]:
        L += ["", "## Timing rows (ms; process value: median of %d calls; invocation value: median of the "
              "build's %d process values)" % (rm["timing"]["calls"], rounds)]
    for t in results["timing"]:
        below = bool(t.get("below_recorded_unit"))
        L += _render_pair(t, "%s (%s)%s" % (t["row"], ", ".join(t["sides"]), ", below the recorded unit" if below
                                             else ""), 3, rounds, below=below, heap=t.get("heap_groups"))
        if t["canonical"]:
            L.append("Canonical result on every process: canon_len %d, canon_fnv %s." % (
                t["canonical"]["canon_len"], t["canonical"]["canon_fnv"]))
    if results["small"]:
        L += ["", "## Small calls (ns per call; process value: element %d, counting from 0, of the %d sorted "
              "samples)" % (rm["small"]["element"], rm["small"]["samples"])]
    for s in results["small"]:
        L += _render_pair(s, "%s %s (%s)" % (s["input"], s["metric"], ", ".join(s["sides"])), 3, rounds)
    if results["fault"]:
        a, b = rm["fault"]["statistic_calls"]
        L += ["", "## Fault rows (worker faults per call; process statistic: mean over calls %d to %d; row value: "
              "median of the %d processes)" % (a, b, rounds), "",
              "| row | side | %s | median | min | max | spread | determinism |" % " | ".join(
                  "round %d" % r for r in range(1, rounds + 1)),
              "|---|---|%s---:|---:|---:|---:|---|" % ("---:|" * rounds)]
        for f in results["fault"]:
            for side, e in f["sides"].items():
                vals = [_f(p["mean_2_30"], 2) for p in e["processes"]] + ["-"] * (rounds - len(e["processes"]))
                flag = ("-" if e["non_deterministic"] is None else "non-deterministic (spread above %s fault per "
                        "call)" % rm["fault"]["spread_flag"] if e["non_deterministic"] else "deterministic")
                L.append("| %s | %s | %s | %s | %s | %s | %s | %s |" % (
                    f["row"], side, " | ".join(vals), _f(e["median"], 2), _f(e["min"], 2), _f(e["max"], 2),
                    _f(e["spread"], 2), flag))
        L += ["", "| row | side | round | call 1 | call 2 | mean of calls 3 to 30 |", "|---|---|---:|---:|---:|---:|"]
        for f in results["fault"]:
            for side, e in f["sides"].items():
                for p in e["processes"]:
                    L.append("| %s | %s | %d | %d | %d | %s |" % (f["row"], side, p["round"], p["call_1"],
                                                                p["call_2"], _f(p["mean_3_30"], 2)))
        L.append("")
        for f in results["fault"]:
            L.append("Canonical result of %s: %s." % (f["row"], f["canonical"]))
    if rec.get("predictions") is not None:
        L += _render_predictions(rec["predictions"])
    if rec["rows_stopped"]:
        L += ["", "## Rows stopped (left out of the tables)", ""]
        for s in rec["rows_stopped"]:
            L.append("- %s: %s" % (s["row"], s["reason"]))
    L.append("")
    return mark_lines(L, rec["deviations"])


def _num_list(values):
    return ", ".join("-" if v is None else str(v) for v in values) or "-"


def _spawn_line(sb):
    ls = sb["launches"]
    return ("Spawn baseline: %s launched %d of %d time(s) by the same process runner and child setup before the first "
            "launch: ru_minflt %s; ru_maxrss %s KiB; this script's resident set before each launch %s KiB." % (
                sb["program"], len(ls), sb["planned"], _num_list([x["ru_minflt"] for x in ls]),
                _num_list([x["ru_maxrss_kib"] for x in ls]), _num_list([x["parent_rss_kib"] for x in ls])))


def _heap_text(groups):
    return ", ".join("%d at %d-%d" % (g["size"], g["min"], g["max"]) for g in groups) or "none"


def _render_predictions(pr):
    L = ["", "## Predictions (file %s, sha256 %s)" % (pr["name"], pr["sha256"]), ""]
    chk = pr.get("check")
    if chk is None:
        L.append("Not checked: %s." % pr.get("note", "the run did not finish"))
        return L
    L += ["| key | low | high | predicted | source | measured | band |", "|---|---:|---:|---:|---|---:|---|"]
    for e in chk["entries"]:
        L.append("| %s | %s | %s | %s | %s | %s | %s |" % (
            e["key"], repr(e["low"]), repr(e["high"]), repr(e["predicted"]), e["source"], _f(e["value"], 4),
            "no measured value" if e["value"] is None else ("inside" if e["inside"] else "outside")))
    sources = pr.get("sources") or {}
    L += ["", "Sources: %s." % ("; ".join("%s (%s, sha256 %s)" % (sid, s["kind"], s["sha256"])
                                         for sid, s in sorted(sources.items())) or "none")]
    L += ["", "Outside their band: %s." % ("; ".join("%s (measured %s, band %s to %s)" % (
        e["key"], _f(e["value"], 4), repr(e["low"]), repr(e["high"])) for e in chk["outside"]) or "none")]
    if chk["unmeasured"]:
        L.append("No measured value: %s." % ", ".join(chk["unmeasured"]))
    if chk["unpredicted"]:
        L.append("Headline keys this run measured without a band: %s." % ", ".join(chk["unpredicted"]))
    return L


def _render_pair(item, title, digits, rounds, below=False, heap=None):
    L = ["", "### " + title, "", "| invocation | build | %s | invocation value |%s" % (" | ".join(
        "round %d" % r for r in range(1, rounds + 1)), " note |" if below else ""),
        "|---|---|%s---:|%s" % ("---:|" * rounds, "---|" if below else "")]
    for inv in item["invocations"]:
        for side in item["sides"]:
            vals = inv["process_values"][side]
            L.append("| %d | %s | %s | %s |%s" % (inv["invocation"], side, " | ".join(_f(v, digits) for v in vals),
                                                _f(inv["values"][side], digits) if inv["values"] else "-",
                                                " below the recorded unit |" if below else ""))
    if below:
        L += ["", "Below the recorded unit: values are printed as measured, in ms to three decimals, with no ratio, "
              "no quiet mark and no median across invocations."]
        if heap is not None:
            L += ["", "Heap states by ru_minflt (no median: below the recorded unit): %s." % "; ".join(
                "%s %s" % (s, _heap_text(heap[s])) for s in item["sides"])]
        return L
    prs = [s for s in item["sides"] if s != "main"]
    med = item["median"]
    if "main" in item["sides"]:
        L += ["", "| invocation | %s | quiet |" % " | ".join("%s / main" % s for s in prs),
              "|---|%s---|" % ("---:|" * len(prs))]
        for inv in item["invocations"]:
            L.append("| %d | %s | %s |" % (inv["invocation"], " | ".join(
                _f(inv["ratios"][s], 4) if inv["ratios"] else "-" for s in prs), inv["quiet"] or "-"))
        L.append("| median | %s | |" % " | ".join(_f(med["ratios"][s], 4) if med and med["ratios"] else "-"
                                                for s in prs))
    else:
        L += ["", "PR-only row: main does not run, so there is no ratio and no quiet mark."]
    if med:
        L += ["", "Median invocation value across %d invocation(s): %s." % (med["invocations"], ", ".join(
            "%s %s%s" % (s, _f(med["values"][s], digits), "" if heap is None else " (heap states by ru_minflt: %s)"
                         % _heap_text(heap[s])) for s in item["sides"]))]
    elif heap is not None:
        L += ["", "Heap states by ru_minflt: %s." % "; ".join("%s %s" % (s, _heap_text(heap[s])) for s in
                                                            item["sides"])]
    return L


def mark_lines(lines, deviations):
    """With a deviation, every line says so: tables get a deviation column, other lines a prefix."""
    if not deviations:
        return "\n".join(lines)
    tag = "; ".join(deviations)
    out, prev_table = [], False
    for line in lines:
        if line.startswith("|"):
            if set(line) <= set("|-: "):
                out.append(line + "---|")
            elif not prev_table:
                out.append(line + " deviation: %s |" % tag)
            else:
                out.append(line + " %s |" % tag)
            prev_table = True
            continue
        prev_table = False
        out.append(("[deviation: %s] %s" % (tag, line)) if line.strip() else line)
    return "\n".join(out)


RAW_COLUMNS = ["seq", "part", "row", "side", "invocation", "round", "position", "metric", "sample", "value",
               "ru_minflt", "ru_maxrss_kib", "load", "wall_s", "note", "deviation"]


def write_raw_csv(path, rec):
    tag = "; ".join(rec["deviations"])
    stopped = set(s["row"] for s in rec["rows_stopped"])
    below = set(rec.get("below_recorded_unit") or [])
    with open(path + ".tmp", "w", encoding="utf-8", newline="") as fh:
        w = csv.writer(fh, lineterminator="\n")
        w.writerow(RAW_COLUMNS)
        for p in rec["processes"]:
            if p.get("parsed") is None:
                continue
            base = [p["seq"], p["part"], p["row"], p["side"], "" if p["invocation"] is None else p["invocation"],
                    p["round"], p["position"]]
            note = "row stopped" if (p["part"] == "timing" and p["row"] in stopped) else (
                "below the recorded unit" if (p["part"] == "timing" and p["row"] in below) else "")
            tail = [p["ru_minflt"], p["ru_maxrss_kib"], "%.2f" % p["load"], "%.6f" % p["wall_s"], note, tag]
            q = p["parsed"]
            if p["part"] == "timing":
                w.writerow(base + ["median_ms", "", "%.3f" % q["median_ms"]] + tail)
            elif p["part"] == "small":
                for key in sorted(q):
                    w.writerow(base + [key, "", repr(q[key]["value"])] + tail)
                    for i, v in enumerate(q[key]["samples"], 1):
                        w.writerow(base + [key, i, repr(v)] + tail)
            else:
                for name in ("mean_2_30", "call_1", "call_2", "mean_3_30"):
                    w.writerow(base + ["faults " + name, "", repr(q[name])] + tail)
    os.replace(path + ".tmp", path)


def headline_keys(rows, rm):
    """Every headline key of a rows file, in rows-file order, with what it reads (spec: Final headline run)."""
    keys = []
    for row in rows:
        if row["part"] == "timing":
            if below_unit(rm, row):
                continue
            ratio = "main" in row["sides"]
            for side in row["sides"]:
                if side != "main" or not ratio:
                    keys.append(("timing %s %s" % (row["name"], side), {"part": "timing", "row": row["name"],
                                                                        "side": side, "ratio": ratio}))
        elif row["part"] == "small":
            ratio = "main" in row["sides"]
            for i in rm["small"]["inputs"]:
                for metric in rm["small"]["metrics"]:
                    for side in row["sides"]:
                        if side != "main" or not ratio:
                            keys.append(("small %s %s %s" % (i, metric, side), {"part": "small", "input": i,
                                                                                "metric": metric, "side": side,
                                                                                "ratio": ratio}))
        else:
            for side in row["sides"]:
                keys.append(("fault %s %s" % (row["name"], side), {"part": "fault", "row": row["name"], "side": side}))
    return keys


def _not_finite(v):
    """Why v is not a finite number, by name (it is one when this returns None): a boolean, null, a string, NaN, an
    infinity or another JSON type. NaN is caught by name, never by a comparison, which NaN passes."""
    if isinstance(v, bool):
        return "a boolean"
    if v is None:
        return "null"
    if isinstance(v, str):
        return "a string"
    if not isinstance(v, (int, float)):
        return "not a number"
    if isinstance(v, float) and math.isnan(v):
        return "NaN"
    if isinstance(v, float) and math.isinf(v):
        return "an infinity"
    return None


PREDICTION_TOP = ("format", "sources", "bands")
PREDICTION_SOURCE = ("kind", "file", "sha256")
PREDICTION_BAND = ("low", "high", "predicted", "source")
PREDICTION_KINDS = ("calibration",)
# Matched whole (fullmatch), so a trailing newline is refused too.
SOURCE_ID = re.compile(r"[a-z0-9-]{1,40}")
SHA256_HEX = re.compile(r"[0-9a-f]{64}")


def _json_kind(v):
    """The JSON type of v, by name (a boolean before a number, since bool is an int)."""
    for kind, name in ((type(None), "null"), (bool, "a boolean"), (str, "a string"), (list, "a list"),
                       ((int, float), "a number")):
        if isinstance(v, kind):
            return name
    return "an object"


def _names(keys):
    return ", ".join(json.dumps(k)[:40] for k in sorted(keys))


def read_predictions(path, rows, rm):
    """A predictions file of format 2 (spec: Final headline run), checked against the rows file before the lock:
    {"format": 2, "sources": {<id>: {"kind", "file", "sha256"}}, "bands": {<key>: {"low", "high", "predicted",
    "source"}}}. Each of the spec's 20 refusals has its own message. The file-level refusals, outside the 20 as in
    the format 1 reader, are a file that cannot be read, is not UTF-8 JSON or not an object, and a bands table that is
    missing, not an object or empty. Returns the file's bytes, its bands and its sources."""
    if os.path.exists(path) and not os.path.isfile(path):
        refuse("predictions", "cannot read the predictions file: not a regular file")
    try:
        with open(path, "rb") as fh:
            data = fh.read()
    except OSError as exc:
        refuse("predictions", "cannot read the predictions file: %s" % exc.__class__.__name__)
    try:
        doc = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError, RecursionError):
        refuse("predictions", "the predictions file is not UTF-8 JSON, or nests too deeply")
    if not isinstance(doc, dict):
        refuse("predictions", "the predictions file is not a JSON object")
    # 1. Format 1 (or any format but 2).
    if "format" not in doc or isinstance(doc["format"], bool) or doc["format"] != 2:
        refuse("predictions", "the predictions file is format %s; compare.py reads format 2 only, {\"format\": 2, "
               "\"sources\": {...}, \"bands\": {...}}, where every band carries its predicted value and its source" % (
                   json.dumps(doc["format"])[:20] if "format" in doc else "(none)"))
    # 18. A key format 2 does not name at the top level.
    extra = set(doc) - set(PREDICTION_TOP)
    if extra:
        refuse("predictions", "the predictions file names %s at the top level, which format 2 does not name (it "
               "holds format, sources and bands)" % _names(extra))
    # 14. No sources table.
    sources = doc.get("sources")
    if not isinstance(sources, dict):
        refuse("predictions", "the predictions file has no \"sources\" table, an object from source id to its kind, "
               "file and sha256")
    for sid, entry in sources.items():
        # 12. A source id outside its pattern.
        if not SOURCE_ID.fullmatch(sid):
            refuse("predictions", "the source id %s is not 1 to 40 lower-case letters, digits and hyphens"
                   % json.dumps(sid)[:60])
        # 15, 16, 17. An entry with no kind, no file or no sha256.
        for name in PREDICTION_SOURCE:
            if not isinstance(entry, dict) or name not in entry:
                refuse("predictions", "the sources entry %s has no %s (each entry is an object with kind, file and "
                       "sha256)" % (sid, name))
        # 19. A key format 2 does not name in a sources entry.
        extra = set(entry) - set(PREDICTION_SOURCE)
        if extra:
            refuse("predictions", "the sources entry %s names %s, which format 2 does not name (an entry holds kind, "
                   "file and sha256)" % (sid, _names(extra)))
        # 10. An unknown kind.
        if not isinstance(entry["kind"], str) or entry["kind"] not in PREDICTION_KINDS:
            refuse("predictions", "the sources entry %s has kind %s, which is not calibration, the one kind a source "
                   "takes" % (sid, json.dumps(entry["kind"])[:40]))
        # 13. A file that is not a string (compare.py never opens it).
        if not isinstance(entry["file"], str):
            refuse("predictions", "the sources entry %s has a file that is not a string" % sid)
        # 11. A sha256 that is not 64 lower-case hex digits.
        if not isinstance(entry["sha256"], str) or not SHA256_HEX.fullmatch(entry["sha256"]):
            refuse("predictions", "the sources entry %s has a sha256 that is not 64 lower-case hex digits" % sid)
    # The bands table itself: refused as the format 1 reader refused it, at file level and outside the 20 (like a
    # file that is not JSON), whether or not the rows file has a headline key: missing, not an object, or empty.
    if "bands" not in doc:
        refuse("predictions", "the predictions file has no \"bands\" table, an object from headline key to its band")
    bands = doc.get("bands")
    if not isinstance(bands, dict):
        refuse("predictions", "the predictions file's \"bands\" is %s, not an object from headline key to its band"
               % _json_kind(bands))
    if not bands:
        refuse("predictions", "the predictions file holds no bands")
    known = dict(headline_keys(rows, rm))
    for key, band in bands.items():
        # 3. A key outside the rows file.
        if key not in known:
            refuse("predictions", "the predictions file names %s, which is not a headline key of the rows file"
                   % json.dumps(key)[:80])
        # 20. A key format 2 does not name in a band.
        if not isinstance(band, dict):
            refuse("predictions", "the band of %s is not an object with low, high, predicted and source" % key)
        extra = set(band) - set(PREDICTION_BAND)
        if extra:
            refuse("predictions", "the band of %s names %s, which format 2 does not name (a band holds low, high, "
                   "predicted and source)" % (key, _names(extra)))
        # 4. A bound that is missing or not a finite number (NaN, an infinity, a string, a boolean, null).
        for b in ("low", "high"):
            why = "missing" if b not in band else _not_finite(band[b])
            if why is not None:
                refuse("predictions", "the %s bound of %s is not a finite number: it is %s" % (b, key, why))
        # 5. Low above high.
        if band["low"] > band["high"]:
            refuse("predictions", "the band of %s has its low bound above its high bound" % key)
        # 6. No predicted value.
        if "predicted" not in band:
            refuse("predictions", "the band of %s has no predicted value" % key)
        # 7. A predicted value that is not a finite number inside its band.
        p = band["predicted"]
        why = _not_finite(p)
        if why is None and p < band["low"]:
            why = "below the band's low bound"
        elif why is None and p > band["high"]:
            why = "above the band's high bound"
        if why is not None:
            refuse("predictions", "the predicted value of %s is not a finite number inside its band: it is %s"
                   % (key, why))
        # 8. No source.
        if "source" not in band:
            refuse("predictions", "the band of %s has no source" % key)
        # 9. A source the sources table does not hold.
        if not isinstance(band["source"], str) or band["source"] not in sources:
            refuse("predictions", "the band of %s names source %s, which the sources table does not hold" % (
                key, json.dumps(band["source"])[:60]))
    # 2. A headline key with no band.
    missing = [k for k, _ in headline_keys(rows, rm) if k not in bands]
    if missing:
        refuse("predictions", "the predictions file has no band for %d headline key(s) of the rows file, the first "
               "%s; every headline key needs one" % (len(missing), json.dumps(missing[0])[:80]))
    return data, bands, sources


def headline_value(results, spec):
    if spec["part"] == "fault":
        for f in results["fault"]:
            if f["row"] == spec["row"]:
                e = f["sides"].get(spec["side"])
                return e["median"] if e else None
        return None
    if spec["part"] == "timing":
        items = [t for t in results["timing"] if t["row"] == spec["row"]]
    else:
        items = [s for s in results["small"] if s["input"] == spec["input"] and s["metric"] == spec["metric"]]
    if not items or not items[0]["median"]:
        return None
    med = items[0]["median"]
    if spec["ratio"]:
        return med["ratios"][spec["side"]] if med["ratios"] else None
    return med["values"][spec["side"]]


def check_predictions(rec, rows, rm, results):
    pr = rec["predictions"]
    if rec["status"] != "finished":
        pr["check"] = None
        pr["note"] = "the run did not finish, so no band was checked"
        return
    known = headline_keys(rows, rm)
    spec = dict(known)
    entries = []
    for key, band in pr["bands"].items():
        v = headline_value(results, spec[key])
        entries.append({"key": key, "low": band["low"], "high": band["high"], "predicted": band["predicted"],
                        "source": band["source"], "value": v,
                        "inside": None if v is None else band["low"] <= v <= band["high"]})
    measured = set(k for k, s in known if headline_value(results, s) is not None)
    pr["check"] = {"entries": entries, "outside": [e for e in entries if e["inside"] is False],
                   "unmeasured": [e["key"] for e in entries if e["value"] is None],
                   "unpredicted": [k for k, _ in known if k in measured and k not in pr["bands"]]}


def write_run_record(run_dir, rec, rows, rm):
    results = compute_results(rec, rows, rm)
    rec["results"] = results
    if rec.get("predictions") is not None:
        check_predictions(rec, rows, rm, results)
    write_json(os.path.join(run_dir, "run.json"), rec)
    write_raw_csv(os.path.join(run_dir, "raw.csv"), rec)
    text = render_tables(rec, results, rm)
    with open(os.path.join(run_dir, "tables.md.tmp"), "w", encoding="utf-8", newline="\n") as fh:
        fh.write(text + "\n")
    os.replace(os.path.join(run_dir, "tables.md.tmp"), os.path.join(run_dir, "tables.md"))


def path_scrubber(work):
    """A function that writes the work folder, the kit folder, both spellings of the home folder, cargo's home and
    the crate sources it names (vendored or registry) as <work>, <kit>, <home>, <cargo> and <crates>, longest
    first, wherever the text holds them. It replaces substrings, not whole paths only, on purpose: a sibling such as
    /data/work2 or a home folder with a suffix prints as <work>2 or <home>.bak, which hides the user name, where a
    whole-path rule would print it."""
    home = os.path.expanduser("~")
    pairs = [(work, "<work>"), (KIT, "<kit>"), (os.path.realpath(home), "<home>"), (home, "<home>")]
    try:
        cargo = cargo_home()
        config = os.path.join(cargo, "config.toml")
        pairs += [(cargo, "<cargo>")] + [(root, "<crates>") for root in crate_roots(
            cargo, "present" if os.path.isfile(config) else None)]
    except (OSError, ValueError):
        pass
    pairs = sorted(set(p for p in pairs if p[0] and p[0] != "/"), key=lambda p: (-len(p[0]), p[1]))

    def scrub(text):
        for root, ph in pairs:
            text = text.replace(root, ph)
        return text
    return scrub


def run(args, hooks=None):
    """The run stage. `hooks` is for the kit's own tests only (a load reader, a sleep and per-part timeouts);
    the command line never sets it."""
    hooks = hooks or {}
    method = load_json(METHOD_PATH, "method.json")
    rm = run_method(method)
    work = os.path.realpath(args.work)
    if not os.path.isdir(work):
        refuse("work", "the work folder does not exist")
    if not RUN_LABEL.match(args.label):
        refuse("args", "--label must match [a-z0-9][a-z0-9-]* (at most 32 characters)")
    quick = bool(getattr(args, "quick", False))
    if quick and args.invocations is not None:
        refuse("args", "--quick runs one invocation; it cannot be combined with --invocations")
    if quick:
        args.invocations = 1
    elif args.invocations is None:
        args.invocations = rm["default_invocations"]
    if args.start < 1 or args.invocations < 1 or args.invocations > rm["max_invocations"]:
        refuse("args", "--start must be at least 1 and --invocations from 1 to %d" % rm["max_invocations"])
    parts = args.parts.split(",")
    if not parts or any(p not in RUN_PARTS for p in parts) or len(set(parts)) != len(parts):
        refuse("args", "--parts takes a comma-separated subset of timing,small,fault")
    parts = [p for p in RUN_PARTS if p in parts]
    cpus = parse_cpus(args.pin_cpus) if args.pin_cpus is not None else None
    no_aslr = bool(getattr(args, "no_aslr", False))
    # From here on a refusal carries the run's deviations (main prints them first); _run adds the folder's marks
    # once it has read them.
    run_devs = run_deviations(cpus, no_aslr, args.invocations, quick, rm)
    try:
        rows_path = resolve_rows(args.rows, rm)
        rows, rows_sha = read_rows(rows_path, method)
        canon = canonical_expected([r for r in rows if r["part"] in parts], method)
        predictions = None
        if getattr(args, "predictions", None) is not None:
            data, bands, sources = read_predictions(args.predictions, rows, rm)
            predictions = {"data": data, "bands": bands, "sources": sources,
                           "name": os.path.basename(args.predictions)}
        opts = {"quick": quick, "no_aslr": no_aslr, "rows_path": rows_path, "canon": canon,
                "predictions": predictions}
        lock = take_lock(work)
        try:
            return _run(args, hooks, method, rm, work, parts, cpus, rows, rows_sha, opts)
        finally:
            os.close(lock)
    except Refusal as r:
        if not r.marks:
            r.marks = list(run_devs)
        raise


def pre_run_checks(method, work):
    """The checks prepare and check make, in run's order: the refused and required variables, REFUSED.json,
    prepare.json, the offline variables, the kit digests (compare.py and method.json against prepare.json's record),
    then every side tree and built program (check_prepared)."""
    check_environment(method, False)
    record = load_prepared(work)
    if record.get("mode", {}).get("offline"):
        check_environment(method, True)
    here = sha256_file(os.path.realpath(__file__))
    if record["inputs"].get("compare.py") != here:
        refuse("input-digest", "compare.py has SHA-256 %s; prepare.json recorded %s; prepare again with this "
               "compare.py" % (here[:16], str(record["inputs"].get("compare.py"))[:16]))
    mine = sha256_file(METHOD_PATH)
    if record["inputs"].get("method.json") != mine:
        refuse("input-digest", "method.json has SHA-256 %s; prepare.json recorded %s; prepare again with this "
               "method.json" % (mine[:16], str(record["inputs"].get("method.json"))[:16]))
    check_prepared(work, record)
    return record, here, mine


def program_entry(work, record, side, prog):
    """A program prepare built, from prepare.json, which must lie inside the work folder."""
    b = record["binaries"][side].get(prog)
    if b is None:
        refuse("binary", "side %s: prepare.json lists no program %s" % (side, prog))
    full = os.path.realpath(os.path.join(work, b["path"]))
    if os.path.isabs(b["path"]) or not full.startswith(work + "/"):
        refuse("binary", "side %s: program %s is not inside the work folder" % (side, prog))
    return {"path": full, "rel": os.path.relpath(full, work), "sha256": b["sha256"]}


def run_deviations(cpus, no_aslr, invocations, quick, rm):
    out = []
    if cpus is not None:
        out.append("cpu pinning to %s" % _ranges(cpus))
    if no_aslr:
        out.append("aslr off")
    if invocations > rm["published_invocations"]:
        out.append("more invocations")
    if quick:
        out.append("quick")
    return out


def _run(args, hooks, method, rm, work, parts, cpus, rows, rows_sha, opts):
    # 1. The checks prepare and check make, in their order; then the folder's own marks (planted, off-pin, locks
    # differ). A refusal after this point carries those marks and the run's deviations, and main prints them first.
    record, here, mine = pre_run_checks(method, work)
    marks, planted, off_pin = folder_marks(method, record, work)
    try:
        return _run_marked(args, hooks, method, rm, work, parts, cpus, rows, rows_sha, opts, record, here, mine,
                           marks, planted, off_pin)
    except Refusal as r:
        r.marks = marks + run_deviations(cpus, opts["no_aslr"], args.invocations, opts["quick"], rm)
        raise


def _run_marked(args, hooks, method, rm, work, parts, cpus, rows, rows_sha, opts, record, here, mine, marks, planted,
                off_pin):
    # A planted folder runs only its plant's rows.
    if planted is not None:
        plant_rows_check(method, planted, rows)
    # 2. Programs: prepare's, from prepare.json, each inside the work folder.
    used = sorted(set(s for r in rows if r["part"] in parts for s in r["sides"]))
    programs = {}
    for side in used:
        if side not in record["binaries"]:
            refuse("sides", "the rows name side %s, which prepare did not build" % side)
        for part in parts:
            prog = rm[part]["program"]
            if not any(r["part"] == part and side in r["sides"] for r in rows):
                continue
            programs[(side, prog)] = program_entry(work, record, side, prog)
    plan = plan_launches(rows, parts, args.start, args.invocations, rm["rounds"])
    persona = personality_adder(rm["no_aslr_personality"]) if opts["no_aslr"] else None
    # 3. The run folder and its record.
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    run_dir = os.path.join(work, "runs", "%s-%s" % (stamp, args.label))
    try:
        os.makedirs(run_dir)
    except FileExistsError:
        refuse("run-folder", "runs/%s-%s exists already" % (stamp, args.label))
    deviations = marks + run_deviations(cpus, opts["no_aslr"], args.invocations, opts["quick"], rm)
    prep_host = record.get("host_line", {})
    # The host line reads (spec: Calibration, Host change during a run): file reads only, between launches. The first
    # read, before the first launch, is the run's host line; one more after every round of every part, one after the
    # last launch, and one before a run that stops early writes its record.
    read_host = hooks.get("host_line") or host_line
    host = run_host_line(record, read_host)
    reads = [{"place": "before", "utc": utc_now(), "differs": host_line_changes(prep_host, host)}]
    timeouts = dict(rm["timeout_s"])
    timeouts.update(hooks.get("timeouts") or {})
    env = dict(rm["child_environment"])
    rec = {
        "stage": "run", "format": 1, "label": args.label, "status": "running", "started_utc": utc_now(),
        "ended_utc": None,
        "inputs": {"compare.py": here, "method.json": mine,
                   "prepare.json": sha256_file(os.path.join(work, "prepare.json")),
                   "rows file": {"name": os.path.basename(opts["rows_path"]), "sha256": rows_sha}},
        "prepare": {"commit_set": record.get("commit_set"), "sides": record.get("sides"),
                    "toolchain": record.get("toolchain"), "mode": record.get("mode"),
                    "started_utc": record.get("started_utc"), "finished_utc": record.get("finished_utc")},
        "options": {"start": args.start, "invocations": args.invocations, "parts": parts,
                    "pin_cpus": _ranges(cpus) if cpus is not None else None, "rounds": rm["rounds"],
                    "quick": opts["quick"], "no_aslr": opts["no_aslr"],
                    "published_invocations": rm["published_invocations"],
                    "predictions": opts["predictions"]["name"] if opts["predictions"] else None},
        "deviations": deviations,
        "planted": planted,
        "off_pin": off_pin,
        "host_line": host,
        "host_line_changed_since_prepare": changed_since_prepare(reads),
        "host_line_reads": reads,
        "child": {"environment": env, "stdin": "/dev/null", "rlimit_as_bytes": rm["rlimit_as_bytes"],
                  "core_dumps": False, "timeout_s": timeouts, "cwd": "<work>", "own_session": True,
                  "personality": ("ADDR_NO_RANDOMIZE (0x%x) added to the persona before exec, other bits kept"
                                  % rm["no_aslr_personality"]) if opts["no_aslr"] else "inherited"},
        "programs": {"%s %s" % k: {"path": v["rel"], "sha256": v["sha256"]} for k, v in sorted(programs.items())},
        "rows": rows,
        "canonical_expected": {name: "%d:%s" % v for name, v in opts["canon"].items()},
        "below_recorded_unit": [r["name"] for r in rows if below_unit(rm, r)],
        "heap_groups": {"faults_per_call": rm["heap_groups"]["faults_per_call"], "calls": rm["heap_groups"]["calls"],
                        "width": heap_group_width(rm)},
        "predictions": None,
        "spawn_baseline": None,
        "plan": [{"part": e[0], "row": e[1]["name"], "side": e[2], "invocation": e[3], "round": e[4],
                  "position": e[5]} for e in plan if e[0] != "wait"],
        "invocations_run": [],
        "load_waits": [],
        "processes": [],
        "rows_stopped": [],
        "failure": None,
        "raw_lines": "stdout and stderr lines as printed, with the work, kit and home folders, cargo's home and the "
                     "crate sources replaced by <work>, <kit>, <home>, <cargo> and <crates>",
        "rusage_note": "ru_minflt and ru_maxrss come from wait4 on each child. The child is forked from this script "
                       "(as the published runs' runner forked its children) and sets its limits before exec, so "
                       "ru_minflt includes the forked copy's faults before exec (about 230 on the development "
                       "host), and ru_maxrss can include memory of this script's that the copy held before exec (on "
                       "Linux its anonymous resident pages). parent_rss_kib, this script's resident set just before "
                       "each launch, is recorded so that floor can be seen.",
    }
    read_load = hooks.get("load") or (lambda: os.getloadavg()[0])
    sleep = hooks.get("sleep") or time.sleep
    scrub = path_scrubber(work)
    canon = {}
    stopped = {}
    t_start = time.monotonic()
    say = (lambda text: print(mark_lines([text], deviations)))
    say("run %s: %d launches planned; parts %s; invocations %d from %d" % (
        args.label, len(rec["plan"]), ",".join(parts), args.invocations if "timing" in parts or "small" in parts
        else 0, args.start))
    say("host: %s" % host_text(host))
    say("programs: %s" % "; ".join("%s %s" % (k, v["sha256"]) for k, v in sorted(rec["programs"].items())))
    write_json(os.path.join(run_dir, "run.json"), rec)

    def read_again(place):
        now = run_host_line(record, read_host)
        reads.append({"place": place, "utc": utc_now(), "differs": host_line_changes(prep_host, now)})
        rec["host_line_changed_since_prepare"] = changed_since_prepare(reads)

    group_ends = round_ends(plan)

    def fail(reason, seq=None):
        rec["status"] = "failed"
        rec["failure"] = {"reason": reason, "seq": seq}
        rec["ended_utc"] = utc_now()
        try:
            read_again("stop")
        except Exception as exc:
            rec["host_line_stop_read_error"] = "%s: %s" % (exc.__class__.__name__, scrub(str(exc))[:200])
        write_run_record(run_dir, rec, rows, rm)
        print(mark_lines(["compare.py: run failed: %s; the record so far is in runs/%s" % (
            reason, os.path.basename(run_dir))], deviations), file=sys.stderr)
        return FAILED_EXIT

    # 4. Before the first launch: the predictions file's copy and digest, then the spawn baseline.
    if opts["predictions"] is not None:
        pr = opts["predictions"]
        with open(os.path.join(run_dir, "predictions.json"), "xb") as fh:
            fh.write(pr["data"])
        rec["predictions"] = {"name": pr["name"], "copy": "predictions.json", "sha256": sha256_bytes(pr["data"]),
                              "format": 2, "sources": pr["sources"], "bands": pr["bands"], "check": None}
        say("predictions: %s, sha256 %s, copied to runs/%s/predictions.json before the first launch" % (
            pr["name"], rec["predictions"]["sha256"], os.path.basename(run_dir)))
        write_json(os.path.join(run_dir, "run.json"), rec)
    sb = rm["spawn_baseline"]
    spawn_program = hooks.get("spawn_program") or sb["program"]
    rec["spawn_baseline"] = {"program": spawn_program, "planned": sb["launches"], "launches": [],
                             "note": "launched by run_process with the children's environment, limits and working "
                                     "folder%s%s; a child's ru_maxrss is never below what it inherited, so read it "
                                     "beside parent_rss_kib" % (", affinity" if cpus is not None else "",
                                                                ", personality" if persona is not None else "")}
    try:
        for i in range(1, sb["launches"] + 1):
            before = _resident_kib()
            res = run_process([spawn_program], work, env, timeouts["small"], rm["rlimit_as_bytes"], cpus, run_dir,
                              persona)
            entry = {"launch": i, "parent_rss_kib": before, "started": res["started"],
                     "exit": res.get("exit"), "signal": res.get("signal"), "timed_out": res.get("timed_out"),
                     "wall_s": res.get("wall_s"), "ru_minflt": res.get("ru_minflt"),
                     "ru_maxrss_kib": res.get("ru_maxrss_kib")}
            rec["spawn_baseline"]["launches"].append(entry)
            if not res["started"] or res["timed_out"] or res["signal"] is not None or res["exit"] != 0:
                return fail("spawn baseline launch %d of %s failed (%s)" % (i, spawn_program, res.get("error") or (
                    "timed out" if res["timed_out"] else "signal %s" % res["signal"] if res["signal"] is not None
                    else "exit status %s" % res["exit"])))
        say("spawn baseline: %s x %d, ru_minflt %s, ru_maxrss %s KiB, parent resident set %s KiB" % (
            spawn_program, sb["launches"], _num_list([x["ru_minflt"] for x in rec["spawn_baseline"]["launches"]]),
            _num_list([x["ru_maxrss_kib"] for x in rec["spawn_baseline"]["launches"]]),
            _num_list([x["parent_rss_kib"] for x in rec["spawn_baseline"]["launches"]])))
        write_json(os.path.join(run_dir, "run.json"), rec)
    except KeyboardInterrupt:
        return fail("interrupted")
    except Exception as exc:
        return fail("internal error: %s: %s" % (exc.__class__.__name__, scrub(str(exc))[:200]))

    try:
        for i, entry in enumerate(plan):
            if entry[0] == "wait":
                lw = rm["load_wait"]
                w = load_wait(read_load, sleep, lw["limit"], lw["every_s"], lw["longest_s"])
                w["invocation"] = entry[1]
                rec["load_waits"].append(w)
                if entry[1] is not None:
                    rec["invocations_run"].append(entry[1])
                say("invocation %s: load %s, waited %d s" % (entry[1] if entry[1] is not None else "-", ", ".join(
                    "%.2f" % x for x in w["readings"]), w["waited_s"]))
                write_json(os.path.join(run_dir, "run.json"), rec)
                continue
            part, row, side, k, r, pos = entry
            if row["name"] in stopped and part == "timing":
                if group_ends[i]:
                    read_again(round_place(entry))
                    write_json(os.path.join(run_dir, "run.json"), rec)
                continue
            prog = programs[(side, rm[part]["program"])]
            if sha256_file_or_none(prog["path"]) != prog["sha256"]:
                return fail("program %s of side %s changed after check" % (rm[part]["program"], side))
            argv = [prog["path"]] + [a.replace("{shape}", row["shape"]).replace("{n}", str(row["n"]))
                                     for a in rm[part]["args"]]
            seq = len(rec["processes"]) + 1
            load = read_load()
            p = {"seq": seq, "part": part, "row": row["name"], "side": side, "invocation": k, "round": r,
                 "position": pos, "launch_utc": utc_now(), "t_s": round(time.monotonic() - t_start, 3),
                 "load": load, "argv": [prog["rel"]] + argv[1:], "program_sha256": prog["sha256"],
                 "parent_rss_kib": _resident_kib()}
            res = run_process(argv, work, env, timeouts[part], rm["rlimit_as_bytes"], cpus, run_dir, persona)
            if not res["started"]:
                p.update({"exit": None, "signal": None, "timed_out": False, "wall_s": 0.0, "ru_minflt": None,
                          "ru_maxrss_kib": None, "stdout": [], "stderr": [], "parsed": None})
                rec["processes"].append(p)
                return fail("process %d (%s %s on %s) did not start: %s" % (seq, part, row["name"], side,
                                                                           res["error"]), seq)
            stdout = scrub(res["stdout"].decode("utf-8", "replace"))
            stderr = scrub(res["stderr"].decode("utf-8", "replace"))
            p.update({"exit": res["exit"], "signal": res["signal"], "timed_out": res["timed_out"],
                      "wall_s": res["wall_s"], "ru_minflt": res["ru_minflt"], "ru_maxrss_kib": res["ru_maxrss_kib"],
                      "stdout": stdout.split("\n"), "stderr": stderr.split("\n"), "parsed": None})
            rec["processes"].append(p)
            what = "process %d (%s %s on %s, invocation %s, round %d)" % (
                seq, part, row["name"], side, "-" if k is None else k, r)
            if res["timed_out"]:
                return fail("%s did not finish within %s s" % (what, timeouts[part]), seq)
            if res["signal"] is not None:
                return fail("%s was killed by signal %d" % (what, res["signal"]), seq)
            if res["exit"] != 0:
                return fail("%s exited with status %s" % (what, res["exit"]), seq)
            if res["too_long"]:
                return fail("%s printed more than %d bytes" % (what, OUTPUT_CAP), seq)
            if part == "timing":
                parsed, why = parse_timing(stdout, row)
            elif part == "small":
                parsed, why = parse_small(stdout, rm)
            else:
                parsed, why = parse_fault(stdout, stderr, rm)
            if parsed is None:
                return fail("%s: output does not parse: %s" % (what, why), seq)
            p["parsed"] = parsed
            if part == "timing":
                c = (parsed["canon_len"], parsed["canon_fnv"])
                want = opts["canon"][row["name"]]
                first = canon.setdefault(row["name"], (side, seq, c))
                reason = None
                if c != want:
                    reason = ("canonical result differs from method.json's: process %d (%s) printed canon_len %d "
                              "canon_fnv %s; method.json's canonical result for %s is canon_len %d canon_fnv %s" % (
                                  seq, side, c[0], c[1], row["name"], want[0], want[1]))
                elif c != first[2]:
                    reason = ("canonical result differs: process %d (%s) printed canon_len %d canon_fnv %s; process "
                              "%d (%s) printed canon_len %d canon_fnv %s" % (
                                  seq, side, c[0], c[1], first[1], first[0], first[2][0], first[2][1]))
                if reason is not None:
                    stopped[row["name"]] = reason
                    rec["rows_stopped"].append({"row": row["name"], "reason": reason, "seq": seq})
                    say("row %s stopped: %s" % (row["name"], reason))
            if group_ends[i]:
                read_again(round_place(entry))
            write_json(os.path.join(run_dir, "run.json"), rec)
        read_again("after")
    except KeyboardInterrupt:
        return fail("interrupted")
    except Exception as exc:
        return fail("internal error: %s: %s" % (exc.__class__.__name__, scrub(str(exc))[:200]))
    after = {k: sha256_file_or_none(v["path"]) == v["sha256"] for k, v in programs.items()}
    if not all(after.values()):
        return fail("a program changed during the run")
    rec["status"] = "finished"
    rec["ended_utc"] = utc_now()
    write_run_record(run_dir, rec, rows, rm)
    code = STOPPED_EXIT if rec["rows_stopped"] else 0
    say("run %s finished: %d processes, %d row(s) stopped%s; wrote runs/%s/run.json, raw.csv and tables.md" % (
        args.label, len(rec["processes"]), len(rec["rows_stopped"]), " (%s); exit status %d" % (
            ", ".join(s["row"] for s in rec["rows_stopped"]), code) if code else "", os.path.basename(run_dir)))
    if rec.get("predictions") and rec["predictions"].get("check"):
        out = rec["predictions"]["check"]["outside"]
        say("predictions: %d key(s) outside their band%s" % (len(out), (": " + ", ".join(e["key"] for e in out))
                                                             if out else ""))
    if rec["host_line_changed_since_prepare"]:
        say("host line changed since prepare: %s (each read is in run.json, host_line_reads)" % ", ".join(
            rec["host_line_changed_since_prepare"]))
    return code


# ---------------------------------------------------------------------------------------------------------------
# results: Identity check 3


def default_result_rows(method, rm, record):
    """Every timing fixture row of method.json on every side prepare built (of main, pr1, pr2), main left out where
    main is exponential, in method.json's order."""
    built = [s for s in RUN_SIDES if s in record["binaries"]]
    if not built:
        refuse("sides", "prepare.json lists none of the sides main, pr1 and pr2")
    rows = []
    for kind, shape, n in method["fixture_rows"]:
        if kind != rm["fixture_kinds"]["timing"]:
            continue
        sides = [s for s in built if not (s == "main" and is_exponential(rm, shape, n))]
        if sides:
            rows.append({"part": "timing", "shape": shape, "n": n, "sides": sides, "name": "%s %d" % (shape, n),
                         "line": None})
    return rows


def results(args, hooks=None):
    """The results stage. `hooks` is for the kit's own tests only (per-part timeouts); the command line never sets
    it."""
    hooks = hooks or {}
    method = load_json(METHOD_PATH, "method.json")
    rm = run_method(method)
    work = os.path.realpath(args.work)
    if not os.path.isdir(work):
        refuse("work", "the work folder does not exist")
    rows, rows_input = None, {"name": None, "sha256": None,
                              "default": "every timing fixture row of method.json on every side prepare built"}
    if args.rows is not None:
        path = resolve_rows(args.rows, rm)
        rows, rows_sha = read_rows(path, method)
        for r in rows:
            if r["part"] != "timing":
                refuse("rows", "rows file line %d: results runs timing rows only (Identity check 3); a %s row is "
                       "refused" % (r["line"], r["part"]))
        canonical_expected(rows, method)
        rows_input = {"name": os.path.basename(path), "sha256": rows_sha, "default": None}
    lock = take_lock(work)
    try:
        return _results(hooks, method, rm, work, rows, rows_input)
    finally:
        os.close(lock)


def _results(hooks, method, rm, work, rows, rows_input):
    # A refusal after the folder's marks are read carries them, and main prints them first.
    record, here, mine = pre_run_checks(method, work)
    marks, planted, off_pin = folder_marks(method, record, work)
    try:
        return _results_marked(hooks, method, rm, work, rows, rows_input, record, here, mine, marks, planted,
                               off_pin)
    except Refusal as r:
        r.marks = list(marks)
        raise


def _results_marked(hooks, method, rm, work, rows, rows_input, record, here, mine, marks, planted, off_pin):
    say = (lambda text, **kw: print(mark_lines([text], marks), **kw))
    if rows is None:
        rows = default_result_rows(method, rm, record)
    expected = canonical_expected(rows, method)
    prog_name = rm["results"]["program"]
    programs = {}
    for row in rows:
        for side in row["sides"]:
            if side not in record["binaries"]:
                refuse("sides", "the rows name side %s, which prepare did not build" % side)
            if side not in programs:
                programs[side] = program_entry(work, record, side, prog_name)
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = os.path.join(work, "results", stamp)
    try:
        os.makedirs(out_dir)
    except FileExistsError:
        refuse("results-folder", "results/%s exists already" % stamp)
    timeouts = dict(rm["timeout_s"])
    timeouts.update(hooks.get("timeouts") or {})
    env = dict(rm["child_environment"])
    prep_host = record.get("host_line", {})
    host = host_line(prep_host.get("rustc_vV"))
    host["binaries"] = {s: {p: b["sha256"] for p, b in sorted(bins.items())}
                        for s, bins in sorted(record["binaries"].items())}
    rec = {
        "stage": "results", "format": 1, "status": "running", "started_utc": utc_now(), "ended_utc": None,
        "check": "Identity check 3: one untimed kit_time process per timing row and side, compared with method.json's "
                 "canonical result for the row",
        "inputs": {"compare.py": here, "method.json": mine,
                   "prepare.json": sha256_file(os.path.join(work, "prepare.json")), "rows file": rows_input},
        "prepare": {"commit_set": record.get("commit_set"), "sides": record.get("sides"),
                    "toolchain": record.get("toolchain"), "mode": record.get("mode"),
                    "started_utc": record.get("started_utc"), "finished_utc": record.get("finished_utc")},
        "deviations": marks,
        "planted": planted,
        "off_pin": off_pin,
        "host_line": host,
        "child": {"environment": env, "stdin": "/dev/null", "rlimit_as_bytes": rm["rlimit_as_bytes"],
                  "core_dumps": False, "timeout_s": timeouts["timing"], "cwd": "<work>", "own_session": True},
        "programs": {"%s %s" % (s, prog_name): {"path": v["rel"], "sha256": v["sha256"]}
                     for s, v in sorted(programs.items())},
        "args": rm["results"]["args"],
        "rows": rows,
        "planned": sum(len(r["sides"]) for r in rows),
        "processes": [],
        "differences": [],
        "failure": None,
        "raw_lines": "stdout and stderr lines as printed, with the work, kit and home folders, cargo's home and the "
                     "crate sources replaced by <work>, <kit>, <home>, <cargo> and <crates>",
    }
    scrub = path_scrubber(work)
    rel_dir = "results/" + stamp
    say("results: %d process(es) planned on %d row(s)" % (rec["planned"], len(rows)))
    say("host: %s" % host_text(host))
    say("programs: %s" % "; ".join("%s %s" % (k, v["sha256"]) for k, v in sorted(rec["programs"].items())))
    write_results_record(out_dir, rec)

    def fail(reason, seq=None):
        rec["status"] = "failed"
        rec["failure"] = {"reason": reason, "seq": seq}
        rec["ended_utc"] = utc_now()
        write_results_record(out_dir, rec)
        say("compare.py: results failed: %s; the record so far is in %s" % (reason, rel_dir), file=sys.stderr)
        return FAILED_EXIT

    try:
        for row in rows:
            for side in [s for s in RUN_SIDES if s in row["sides"]]:
                prog = programs[side]
                if sha256_file_or_none(prog["path"]) != prog["sha256"]:
                    return fail("program %s of side %s changed after check" % (prog_name, side))
                argv = [prog["path"]] + [a.replace("{shape}", row["shape"]).replace("{n}", str(row["n"]))
                                         for a in rm["results"]["args"]]
                seq = len(rec["processes"]) + 1
                want = expected[row["name"]]
                p = {"seq": seq, "row": row["name"], "side": side, "launch_utc": utc_now(),
                     "argv": [prog["rel"]] + argv[1:], "program_sha256": prog["sha256"],
                     "parent_rss_kib": _resident_kib(), "expected": "%d:%s" % want}
                res = run_process(argv, work, env, timeouts["timing"], rm["rlimit_as_bytes"], None, out_dir)
                what = "process %d (%s on %s)" % (seq, row["name"], side)
                if not res["started"]:
                    p.update({"exit": None, "signal": None, "timed_out": False, "wall_s": 0.0, "ru_minflt": None,
                              "ru_maxrss_kib": None, "stdout": [], "stderr": [], "parsed": None, "printed": None,
                              "equal": None})
                    rec["processes"].append(p)
                    return fail("%s did not start: %s" % (what, res["error"]), seq)
                stdout = scrub(res["stdout"].decode("utf-8", "replace"))
                stderr = scrub(res["stderr"].decode("utf-8", "replace"))
                p.update({"exit": res["exit"], "signal": res["signal"], "timed_out": res["timed_out"],
                          "wall_s": res["wall_s"], "ru_minflt": res["ru_minflt"],
                          "ru_maxrss_kib": res["ru_maxrss_kib"], "stdout": stdout.split("\n"),
                          "stderr": stderr.split("\n"), "parsed": None, "printed": None, "equal": None})
                rec["processes"].append(p)
                if res["timed_out"]:
                    return fail("%s did not finish within %s s" % (what, timeouts["timing"]), seq)
                if res["signal"] is not None:
                    return fail("%s was killed by signal %d" % (what, res["signal"]), seq)
                if res["exit"] != 0:
                    return fail("%s exited with status %s" % (what, res["exit"]), seq)
                if res["too_long"]:
                    return fail("%s printed more than %d bytes" % (what, OUTPUT_CAP), seq)
                parsed, why = parse_timing(stdout, row)
                if parsed is None:
                    return fail("%s: output does not parse: %s" % (what, why), seq)
                p["parsed"] = parsed
                got = (parsed["canon_len"], parsed["canon_fnv"])
                p["printed"] = "%d:%s" % got
                p["equal"] = got == want
                if not p["equal"]:
                    rec["differences"].append({"row": row["name"], "side": side, "seq": seq,
                                               "expected": p["expected"], "printed": p["printed"]})
                    say("results: %s on %s differs: printed %s, method.json's canonical result is %s" % (
                        row["name"], side, p["printed"], p["expected"]))
                write_results_record(out_dir, rec)
    except KeyboardInterrupt:
        return fail("interrupted")
    except Exception as exc:
        return fail("internal error: %s: %s" % (exc.__class__.__name__, scrub(str(exc))[:200]))
    if not all(sha256_file_or_none(v["path"]) == v["sha256"] for v in programs.values()):
        return fail("a program changed during the results stage")
    rec["status"] = "finished"
    rec["ended_utc"] = utc_now()
    write_results_record(out_dir, rec)
    code = STOPPED_EXIT if rec["differences"] else 0
    say("results finished: %d process(es), %d difference(s); exit status %d; wrote %s/results.json and results.md"
        % (len(rec["processes"]), len(rec["differences"]), code, rel_dir))
    return code


def write_results_record(out_dir, rec):
    write_json(os.path.join(out_dir, "results.json"), rec)
    L = ["# compare.py results", "", "Status: %s%s. Started %s%s." % (
        rec["status"], (" (%s)" % rec["failure"]["reason"]) if rec.get("failure") else "", rec["started_utc"],
        (", ended %s" % rec["ended_utc"]) if rec.get("ended_utc") else ""), "",
        "Host: %s." % host_text(rec["host_line"]),
        "Programs: %s." % "; ".join("%s %s" % (k, v["sha256"]) for k, v in sorted(rec["programs"].items())), "",
        "%s. Arguments: %s. Rows: %s; %d of %d process(es) ran." % (
            rec["check"], " ".join(rec["args"]), rec["inputs"]["rows file"]["name"] or rec["inputs"]["rows file"][
                "default"], len(rec["processes"]), rec["planned"]), "",
        "| row | side | method.json canonical | printed | result |", "|---|---|---|---|---|"]
    for p in rec["processes"]:
        L.append("| %s | %s | %s | %s | %s |" % (p["row"], p["side"], p["expected"], p["printed"] or "-",
                                               "equal" if p["equal"] else "differs" if p["equal"] is False
                                               else "process failed"))
    L += ["", "Differences: %s." % ("; ".join("%s on %s printed %s, expected %s" % (
        d["row"], d["side"], d["printed"], d["expected"]) for d in rec["differences"]) or "none"), ""]
    with open(os.path.join(out_dir, "results.md.tmp"), "w", encoding="utf-8", newline="\n") as fh:
        fh.write(mark_lines(L, rec.get("deviations") or []) + "\n")
    os.replace(os.path.join(out_dir, "results.md.tmp"), os.path.join(out_dir, "results.md"))


def main(argv):
    parser = argparse.ArgumentParser(prog="compare.py", description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="stage")
    p = sub.add_parser("prepare", help="check inputs, make and build both sides, check flags and fixtures")
    p.add_argument("--commits", required=True, help="commits file: {\"set\": name, \"sides\": [{name, commit}]}")
    p.add_argument("--repo", required=True, help="a git repository that holds every commit")
    p.add_argument("--work", required=True, help="an empty or new folder for trees, builds and records")
    p.add_argument("--toolchain", help="rustup toolchain name (default: method.json's)")
    p.add_argument("--locked", action="store_true", help="build with --locked and network access instead of "
                   "--frozen offline")
    p.add_argument("--freeze-lines", action="store_true", help="write the normalized rustc lines into "
                   "<work>/method.draft.json instead of comparing them with method.json")
    p.add_argument("--plant", default=None, help="build a separate planted folder for the self-tests: apply "
                   "method.json's pinned patch of this plant (delay or alloc) to each PR side, never to main")
    p.add_argument("--any-toolchain", action="store_true", help="build even when the toolchain or the frozen lines "
                   "differ from method.json; both are kept in prepare.json, and run and results mark every line "
                   "off-pin")
    p.add_argument("--base", default=None, help="build main from this full commit SHA, which the repository must "
                   "hold, instead of the commits file's; marks every result off-pin")
    c = sub.add_parser("check", help="re-check a prepared work folder")
    c.add_argument("--work", required=True)
    r = sub.add_parser("run", help="check a prepared work folder, then time its programs with the Method")
    r.add_argument("--work", required=True, help="a folder prepare wrote")
    r.add_argument("--rows", required=True, help="rows file: <part>\\t<shape>\\t<n>\\t<sides> per line, or "
                   "'headline' for the kit's rows.headline.tsv")
    r.add_argument("--label", required=True, help="the run's name; the record goes to runs/<UTC stamp>-<label>/")
    r.add_argument("--start", type=int, default=1, help="the first invocation's number (default 1)")
    r.add_argument("--invocations", type=int, default=None, help="how many invocations (default: method.json's; "
                   "above the published three, a deviation marked on every output line)")
    r.add_argument("--quick", action="store_true", help="one invocation, marked quick on every output line; its "
                   "numbers support no claim (refused with --invocations)")
    r.add_argument("--parts", default="timing,small,fault", help="which parts run (default timing,small,fault)")
    r.add_argument("--pin-cpus", default=None, help="pin every process to these CPUs (a deviation, marked on "
                   "every output line)")
    r.add_argument("--no-aslr", action="store_true", help="give each child the ADDR_NO_RANDOMIZE personality "
                   "before exec (a deviation, marked on every output line)")
    r.add_argument("--predictions", default=None, help="a predictions file; copied into the run folder before the "
                   "first launch, and every key outside its band is listed after the run")
    s = sub.add_parser("results", help="check a prepared work folder, then compare one untimed timing process per "
                       "row and side with method.json's canonical results (Identity check 3)")
    s.add_argument("--work", required=True, help="a folder prepare wrote")
    s.add_argument("--rows", default=None, help="rows file of timing rows, or 'headline' (default: every timing "
                   "fixture row on every side prepare built)")
    args = parser.parse_args(argv)
    try:
        if args.stage == "prepare":
            return prepare(args)
        if args.stage == "check":
            return check(args)
        if args.stage == "run":
            return run(args)
        if args.stage == "results":
            return results(args)
        parser.print_help()
        return 1
    except Refusal as r:
        # The marks of a folder whose marks were read come first; the message is scrubbed like every output.
        mark = ("[deviation: %s] " % "; ".join(r.marks)) if getattr(r, "marks", None) else ""
        print("%scompare.py: refused [%s]: %s" % (mark, r.code, scrub_for(args)(r.message)), file=sys.stderr)
        return REFUSED_EXIT
    except Exception as exc:
        print("compare.py: internal error: %s: %s" % (exc.__class__.__name__, scrub_for(args)(str(exc))),
              file=sys.stderr)
        return 1


def scrub_for(args):
    """path_scrubber for the stage's work folder, or for no work folder when the arguments name none."""
    work = getattr(args, "work", None)
    return path_scrubber(os.path.realpath(work) if work else "")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
