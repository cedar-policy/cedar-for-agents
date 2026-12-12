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

//! Tests for value constraints: exact numbers, equality keys, rendering, and validation of every
//! keyword at every supported schema location.

use super::*;
use crate::constraints::test_support::{
    checked_input, checked_server_input, checked_server_output,
};
use crate::data::{Input, Output, TypedValue};
use crate::description::{
    Parameters, Property, PropertyTypeDef, ServerDescription, ToolDescription,
};
use crate::err::{DeserializationError, ValidationError};
use crate::parser::json_parser::JsonParser;
use crate::validation::visits;

use cool_asserts::assert_matches;
use miette::Diagnostic;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

// ------------------------------------------------------------------------------------------------
// Helpers
// ------------------------------------------------------------------------------------------------

fn num(token: &str) -> ExactNumber {
    ExactNumber::parse(token).unwrap_or_else(|e| panic!("{token}: {e:?}"))
}

fn nonzero(negative: bool, digits: &str, exponent: i64) -> ExactNumber {
    ExactNumber::NonZero {
        negative,
        digits: digits.into(),
        exponent,
    }
}

/// A server with one tool `t` whose input has the single property `p` with schema `schema`.
fn server_with(schema: &str) -> String {
    format!(
        r#"{{"result": {{"tools": [{{"name": "t", "inputSchema": {{"type": "object", "properties": {{"p": {schema}}}}}}}]}}}}"#
    )
}

fn load(schema: &str) -> Result<ServerDescription, DeserializationError> {
    ServerDescription::from_json_str(&server_with(schema))
}

fn call_json(arg: &str) -> String {
    format!(r#"{{"params": {{"name": "t", "arguments": {{"p": {arg}}}}}}}"#)
}

fn check(schema: &str, arg: &str) -> Result<TypedValue, ValidationError> {
    let server = load(schema).unwrap_or_else(|e| panic!("{schema} should load: {e:?}"));
    let input = Input::from_json_str(&call_json(arg)).unwrap_or_else(|e| panic!("{arg}: {e:?}"));
    checked_server_input(&server, &input)
        .map(|typed| typed.get_arg("p").cloned().unwrap_or(TypedValue::Null))
}

fn passes(schema: &str, arg: &str) -> bool {
    check(schema, arg).is_ok()
}

/// The keyword of a `ConstraintViolated` error, or a description of any other outcome.
fn outcome(result: &Result<TypedValue, ValidationError>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(ValidationError::ConstraintViolated(v)) => format!("violated {}", v.keyword()),
        Err(ValidationError::InvalidValueForUnionType) => "union".to_string(),
        Err(other) => format!("other {other:?}"),
    }
}

fn assert_violates(schema: &str, arg: &str, keyword: &str) {
    let result = check(schema, arg);
    assert_eq!(
        outcome(&result),
        format!("violated {keyword}"),
        "schema {schema} arg {arg}"
    );
}

fn assert_passes(schema: &str, arg: &str) {
    let result = check(schema, arg);
    assert_eq!(outcome(&result), "ok", "schema {schema} arg {arg}");
}

fn help_of(err: &DeserializationError) -> String {
    err.help().map(|h| h.to_string()).unwrap_or_default()
}

fn assert_load_error_names(schema: &str, keyword: &str) {
    match load(schema) {
        Ok(_) => panic!("{schema} should not load"),
        Err(e) => {
            let help = help_of(&e);
            assert!(
                help.contains(&format!("`{keyword}`")),
                "{schema}: help {help:?} should name {keyword}"
            );
        }
    }
}

fn union_index(result: &Result<TypedValue, ValidationError>) -> Option<usize> {
    match result {
        Ok(TypedValue::Union { index, .. }) => Some(*index),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------------
// Exact numbers
// ------------------------------------------------------------------------------------------------

#[test]
fn exact_number_normal_forms() {
    assert_eq!(num("0"), ExactNumber::Zero);
    assert_eq!(num("-0.00e999999999999999999999"), ExactNumber::Zero);
    assert_eq!(num("-0e999999999999999999999"), ExactNumber::Zero);
    assert_eq!(
        num("0.000E-99999999999999999999999999999999999999999"),
        ExactNumber::Zero
    );
    assert_eq!(num("10.00"), nonzero(false, "1", 1));
    assert_eq!(num("1e1"), nonzero(false, "1", 1));
    assert_eq!(num("-1.201"), nonzero(true, "1201", -3));
    assert_eq!(num("0.0012300"), nonzero(false, "123", -5));
    assert_eq!(num("1E+02"), nonzero(false, "1", 2));
    assert_eq!(num("1.0E-7"), nonzero(false, "1", -7));
    assert_eq!(num("1e-07"), nonzero(false, "1", -7));
    assert_eq!(
        num("0.1e9223372036854775808"),
        nonzero(false, "1", i64::MAX)
    );
    assert_eq!(
        num("10e-9223372036854775809"),
        nonzero(false, "1", i64::MIN)
    );
}

#[test]
fn exact_number_out_of_range_and_malformed() {
    for token in [
        "10e9223372036854775807",
        "0.1e-9223372036854775808",
        "1e9223372036854775808",
        "1e-9223372036854775809",
        "1e99999999999999999999999999999999999999999",
        "-5e-99999999999999999999999999999999999999999",
    ] {
        assert_eq!(
            ExactNumber::parse(token),
            Err(NumberError::OutOfRange),
            "{token}"
        );
    }
    for token in [
        "", "-", "+1", "01", "1.", ".5", "1e", "1e+", "1x", "--1", "1.2.3", "1ee2",
    ] {
        assert_eq!(
            ExactNumber::parse(token),
            Err(NumberError::Malformed),
            "{token}"
        );
    }
}

/// Exact comparisons, and the exponent spellings real serializers emit.
const COMPARISONS: &[(&str, Ordering, &str)] = &[
    ("-0.00", Ordering::Equal, "0e5"),
    ("10.00", Ordering::Equal, "1e1"),
    ("1.201", Ordering::Greater, "1.2"),
    ("-1.201", Ordering::Less, "-1.2"),
    ("9007199254740993", Ordering::Greater, "9007199254740992"),
    ("1e400", Ordering::Greater, "1e399"),
    (
        "9e9223372036854775807",
        Ordering::Greater,
        "89e9223372036854775806",
    ),
    ("1e-9223372036854775808", Ordering::Greater, "0"),
    (
        "0.1e9223372036854775808",
        Ordering::Equal,
        "1e9223372036854775807",
    ),
    (
        "10e-9223372036854775809",
        Ordering::Equal,
        "1e-9223372036854775808",
    ),
    ("1E2", Ordering::Equal, "100"),
    ("1e+2", Ordering::Equal, "1e2"),
    ("1e-07", Ordering::Equal, "1e-7"),
    ("1E+02", Ordering::Equal, "100"),
    ("1.0E-7", Ordering::Equal, "1e-7"),
    ("-1", Ordering::Less, "0"),
    ("-1e400", Ordering::Less, "-1e399"),
    ("12", Ordering::Equal, "120e-1"),
];

#[test]
fn exact_number_comparison_table() {
    for &(left, relation, right) in COMPARISONS {
        assert_eq!(num(left).cmp(&num(right)), relation, "{left} vs {right}");
        assert_eq!(
            num(right).cmp(&num(left)),
            relation.reverse(),
            "{right} vs {left}"
        );
        assert_eq!(
            num(left) == num(right),
            relation == Ordering::Equal,
            "{left} == {right}"
        );
    }
}

/// The ordering a `type: number` property observes through the SDK, from its exclusive bounds and
/// `const`.
fn sdk_order(left: &str, right: &str) -> Ordering {
    let greater = passes(
        &format!(r#"{{"type": "number", "exclusiveMinimum": {right}}}"#),
        left,
    );
    let less = passes(
        &format!(r#"{{"type": "number", "exclusiveMaximum": {right}}}"#),
        left,
    );
    let equal = passes(&format!(r#"{{"type": "number", "const": {right}}}"#), left);
    let at_least = passes(
        &format!(r#"{{"type": "number", "minimum": {right}}}"#),
        left,
    );
    let at_most = passes(
        &format!(r#"{{"type": "number", "maximum": {right}}}"#),
        left,
    );
    match (greater, less, equal) {
        (true, false, false) => {
            assert!(at_least && !at_most, "{left} > {right}");
            Ordering::Greater
        }
        (false, true, false) => {
            assert!(!at_least && at_most, "{left} < {right}");
            Ordering::Less
        }
        (false, false, true) => {
            assert!(at_least && at_most, "{left} = {right}");
            Ordering::Equal
        }
        other => panic!("{left} vs {right}: inconsistent {other:?}"),
    }
}

#[test]
fn exact_number_comparison_table_through_sdk() {
    for &(left, relation, right) in COMPARISONS {
        assert_eq!(sdk_order(left, right), relation, "{left} vs {right}");
        assert_eq!(
            sdk_order(right, left),
            relation.reverse(),
            "{right} vs {left}"
        );
    }
}

#[test]
fn zero_spellings() {
    let zeros = ["0", "-0", "0.0", "0e5", "-0.00", "0E-3"];
    for zero in zeros {
        for keyword in ["const", "minimum", "maximum"] {
            assert_passes(&format!(r#"{{"type": "number", "{keyword}": 0}}"#), zero);
        }
        assert_violates(
            r#"{"type": "number", "exclusiveMinimum": 0}"#,
            zero,
            "exclusiveMinimum",
        );
        assert_violates(
            r#"{"type": "number", "exclusiveMaximum": 0}"#,
            zero,
            "exclusiveMaximum",
        );
    }
    assert_violates(
        r#"{"type": "array", "uniqueItems": true}"#,
        "[0, -0]",
        "uniqueItems",
    );
    assert_passes(r#"{"const": 0}"#, "-0e999999999999999999999");
}

#[test]
fn out_of_range_numbers_at_load_and_on_instances() {
    for token in ["10e9223372036854775807", "0.1e-9223372036854775808"] {
        // Load: a bound or a number anywhere inside `const`.
        for keyword in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
            assert_load_error_names(
                &format!(r#"{{"type": "number", "{keyword}": {token}}}"#),
                keyword,
            );
        }
        assert_load_error_names(&format!(r#"{{"const": {{"x": [1, {token}]}}}}"#), "const");

        // Instance: each keyword that needs the number fails; nothing else changes.
        assert_passes(r#"{"type": "number"}"#, token);
        for keyword in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
            assert_violates(
                &format!(r#"{{"type": "number", "{keyword}": 0}}"#),
                token,
                keyword,
            );
        }
        assert_violates(
            r#"{"const": {"x": 1}}"#,
            &format!(r#"{{"x": {token}}}"#),
            "const",
        );
        assert_violates(
            r#"{"const": "a string"}"#,
            &format!(r#"[{{"x": {token}}}]"#),
            "const",
        );
        assert_violates(
            r#"{"type": "array", "uniqueItems": true}"#,
            &format!(r#"[{{"x": {token}}}]"#),
            "uniqueItems",
        );
        assert_passes(
            r#"{"type": "array", "uniqueItems": false}"#,
            &format!(r#"[{{"x": {token}}}]"#),
        );
        assert_passes(r#"{"type": "array"}"#, &format!(r#"[{{"x": {token}}}]"#));
        // A keyword for another JSON type never parses the number.
        assert_passes(r#"{"minLength": 1}"#, token);
    }
}

// ---- property-style checks of the normal form: sound, idempotent and complete ----

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A reference value `sign × m × 10^k`, with `m` at most 12 digits and `|k| <= 12`, so two values
/// can be compared exactly in `i128` by scaling to a common exponent.
#[derive(Debug, Clone, Copy)]
struct Reference {
    negative: bool,
    m: u64,
    k: i32,
}

impl Reference {
    fn scaled(self, to: i32) -> i128 {
        let mut v = i128::from(self.m);
        for _ in to..self.k {
            v *= 10;
        }
        if self.negative {
            -v
        } else {
            v
        }
    }

    fn cmp(self, other: Self) -> Ordering {
        let to = self.k.min(other.k);
        self.scaled(to).cmp(&other.scaled(to))
    }

    /// The normal form computed independently of the parser.
    fn normal_form(self) -> ExactNumber {
        if self.m == 0 {
            return ExactNumber::Zero;
        }
        let (mut m, mut k) = (self.m, i64::from(self.k));
        while m % 10 == 0 {
            m /= 10;
            k += 1;
        }
        nonzero(self.negative, &m.to_string(), k)
    }

    /// One of many JSON spellings of this value: the point moved, zeros padded on either side
    /// of the coefficient, and the exponent written with `e` or `E`, an optional `+`, and leading
    /// zeros.
    fn spelling(self, rng: &mut Rng) -> String {
        // Coefficient digits with extra trailing zeros, compensated in the exponent.
        let extra_zeros = rng.below(4) as usize;
        let mut digits = self.m.to_string();
        digits.extend(std::iter::repeat_n('0', extra_zeros));
        let mut exponent = i64::from(self.k) - extra_zeros as i64;
        // Move the decimal point `frac` digits from the right (padding with leading zeros).
        let frac = rng.below(digits.len() as u64 + 3) as usize;
        while digits.len() <= frac {
            digits.insert(0, '0');
        }
        exponent += frac as i64;
        let (int_part, frac_part) = digits.split_at(digits.len() - frac);
        let int_part = int_part.trim_start_matches('0');
        let int_part = if int_part.is_empty() { "0" } else { int_part };
        let mut token = String::new();
        if self.negative {
            token.push('-');
        }
        token.push_str(int_part);
        if !frac_part.is_empty() {
            token.push('.');
            token.push_str(frac_part);
        }
        if exponent != 0 || rng.below(3) == 0 {
            token.push(if rng.below(2) == 0 { 'e' } else { 'E' });
            if exponent >= 0 && rng.below(2) == 0 {
                token.push('+');
            }
            if exponent < 0 {
                token.push('-');
            }
            for _ in 0..rng.below(3) {
                token.push('0');
            }
            token.push_str(&exponent.unsigned_abs().to_string());
        }
        token
    }

    fn random(rng: &mut Rng) -> Self {
        let m = match rng.below(8) {
            0 => 0,
            1 => rng.below(10),
            _ => rng.below(1_000_000_000_000),
        };
        Self {
            negative: rng.below(2) == 0,
            m,
            k: rng.below(25) as i32 - 12,
        }
    }
}

fn spell_normal_form(n: &ExactNumber) -> String {
    match n {
        ExactNumber::Zero => "0".to_string(),
        ExactNumber::NonZero {
            negative,
            digits,
            exponent,
        } => format!("{}{digits}e{exponent}", if *negative { "-" } else { "" }),
    }
}

#[test]
fn normal_form_is_sound_and_idempotent() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..20_000 {
        let value = Reference::random(&mut rng);
        let token = value.spelling(&mut rng);
        let parsed = num(&token);
        // Sound: the parser's normal form is the independently computed one.
        assert_eq!(parsed, value.normal_form(), "{token} for {value:?}");
        // Idempotent: spelling the normal form and parsing it again gives it back.
        assert_eq!(num(&spell_normal_form(&parsed)), parsed, "{token}");
    }
}

#[test]
fn normal_form_is_complete() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for _ in 0..20_000 {
        let left = Reference::random(&mut rng);
        // Half of the pairs are the same value spelled twice, the rest independent values.
        let right = if rng.below(2) == 0 {
            left
        } else {
            Reference::random(&mut rng)
        };
        let (left_token, right_token) = (left.spelling(&mut rng), right.spelling(&mut rng));
        let (l, r) = (num(&left_token), num(&right_token));
        let expected = left.cmp(right);
        // Equal values have equal normal forms, unequal values different ones, and the order is
        // the numeric order.
        assert_eq!(
            l == r,
            expected == Ordering::Equal,
            "{left_token} vs {right_token}"
        );
        assert_eq!(l.cmp(&r), expected, "{left_token} vs {right_token}");
    }
}

// ------------------------------------------------------------------------------------------------
// Equality keys
// ------------------------------------------------------------------------------------------------

#[test]
fn recursive_equality() {
    let unique = r#"{"type": "array", "uniqueItems": true}"#;
    assert_violates(
        unique,
        r#"[{"a": 1, "b": 2}, {"b": 2, "a": 1.0}]"#,
        "uniqueItems",
    );
    assert_passes(unique, "[[1, 2], [2, 1]]");
    assert_violates(unique, "[1, 2, 1]", "uniqueItems");
    assert_passes(unique, r#"[1, "1", true]"#);
    assert_passes(unique, r#"[{"a": 1}, {"a": 2}]"#);
    assert_passes(unique, r#"[false, 0, null, "", [], {}]"#);
    assert_violates(unique, "[[1, 2e0], [1.0, 2]]", "uniqueItems");
    assert_passes(r#"{"type": "array", "uniqueItems": false}"#, "[1, 1]");

    let constant = r#"{"const": {"a": 1, "b": [1, 2]}}"#;
    assert_passes(constant, r#"{"b": [1.0, 2], "a": 1e0}"#);
    assert_violates(constant, r#"{"a": 1, "b": [2, 1]}"#, "const");
    assert_violates(constant, r#"{"a": 1}"#, "const");
    assert_violates(constant, r#"{"a": 1, "b": [1, 2], "c": null}"#, "const");
}

#[test]
fn const_on_every_json_type() {
    let values = [
        "null",
        "true",
        "1.5",
        r#""s""#,
        "[1, [2]]",
        r#"{"k": {"n": 1}}"#,
    ];
    for (i, expected) in values.iter().enumerate() {
        let schema = format!(r#"{{"const": {expected}}}"#);
        for (j, value) in values.iter().enumerate() {
            let result = check(&schema, value);
            if i == j {
                assert_eq!(outcome(&result), "ok", "{schema} {value}");
            } else {
                assert_eq!(outcome(&result), "violated const", "{schema} {value}");
            }
        }
    }
    assert_violates(r#"{"const": 1}"#, r#""1""#, "const");
    assert_violates(r#"{"const": false}"#, "0", "const");
    assert_violates(r#"{"const": {}}"#, "null", "const");
    assert_violates(r#"{"const": "e\u0301"}"#, r#""é""#, "const");
    assert_passes(r#"{"const": "\u00e9"}"#, r#""é""#);
}

// ------------------------------------------------------------------------------------------------
// Rendering of the offending value
// ------------------------------------------------------------------------------------------------

fn rendered(schema: &str, arg: &str) -> (String, String) {
    match check(schema, arg) {
        Err(ValidationError::ConstraintViolated(v)) => {
            (v.keyword().to_string(), v.value().to_string())
        }
        other => panic!("{schema} {arg}: expected a violation, got {other:?}"),
    }
}

#[test]
fn rendering_of_offending_values() {
    let schema = r#"{"type": "object", "properties": {"a": {"type": "integer"}, "b": {"type": "string"}}, "const": {"a": 1, "b": "z"}}"#;
    assert_eq!(
        rendered(schema, r#"{"b": "q\"\u0001\n\\", "a": 1}"#),
        (
            "const".to_string(),
            r#"{"a":1,"b":"q\"\u0001\n\\"}"#.to_string()
        )
    );
    assert_eq!(
        rendered(r#"{"maxLength": 1}"#, r#""\b\f\n\r\t\u001f\u007f\u2028/""#),
        (
            "maxLength".to_string(),
            "\"\\b\\f\\n\\r\\t\\u001f\u{7f}\u{2028}/\"".to_string()
        )
    );
    assert_eq!(
        rendered(
            r#"{"maxItems": 0}"#,
            "[1.0E+2, -0, true, false, null, [], {}]"
        ),
        (
            "maxItems".to_string(),
            "[1.0E+2,-0,true,false,null,[],{}]".to_string()
        )
    );
    // A long non-ASCII value keeps its first 100 scalar values, the opening quote included.
    let long = "é".repeat(150);
    let (keyword, value) = rendered(r#"{"maxLength": 1}"#, &format!("\"{long}\""));
    assert_eq!(keyword, "maxLength");
    assert_eq!(value, format!("\"{}", "é".repeat(99)));
    assert_eq!(value.chars().count(), 100);
    // Nested objects sort by decoded name; the cut can fall inside a nested value.
    let (_, value) = rendered(
        r#"{"maxItems": 0}"#,
        &format!(r#"[{{"\u0062": 1, "a": "{}"}}]"#, "x".repeat(200)),
    );
    assert_eq!(value, format!(r#"[{{"a":"{}"#, "x".repeat(93)));
    // The error message carries the keyword and the rendering.
    let err = check(r#"{"type": "integer", "minimum": 3}"#, "2").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Value violates the `minimum` constraint: 2"
    );
    assert_eq!(
        err.code().map(|c| c.to_string()),
        Some("validation_error::constraint_violated".to_string())
    );
}

// ------------------------------------------------------------------------------------------------
// Every keyword at every location
// ------------------------------------------------------------------------------------------------

/// `(keyword, type part, keyword part, passing value, failing value)`.
const KEYWORD_CASES: &[(&str, &str, &str, &str, &str)] = &[
    (
        "minimum",
        r#""type": "integer""#,
        r#""minimum": 5"#,
        "5",
        "4",
    ),
    (
        "maximum",
        r#""type": "integer""#,
        r#""maximum": 5"#,
        "5",
        "6",
    ),
    (
        "exclusiveMinimum",
        r#""type": "number""#,
        r#""exclusiveMinimum": 5"#,
        "5.0001",
        "5",
    ),
    (
        "exclusiveMaximum",
        r#""type": "number""#,
        r#""exclusiveMaximum": 5"#,
        "4.9999",
        "5.0",
    ),
    (
        "minLength",
        r#""type": "string""#,
        r#""minLength": 2"#,
        r#""ab""#,
        r#""a""#,
    ),
    (
        "maxLength",
        r#""type": "string""#,
        r#""maxLength": 2"#,
        r#""ab""#,
        r#""abc""#,
    ),
    (
        "minItems",
        r#""type": "array", "items": {"type": "integer"}"#,
        r#""minItems": 1"#,
        "[1]",
        "[]",
    ),
    (
        "maxItems",
        r#""type": "array", "items": {"type": "integer"}"#,
        r#""maxItems": 1"#,
        "[1]",
        "[1, 2]",
    ),
    (
        "uniqueItems",
        r#""type": "array", "items": {"type": "integer"}"#,
        r#""uniqueItems": true"#,
        "[1, 2]",
        "[1, 1]",
    ),
    (
        "const",
        r#""type": "string""#,
        r#""const": "x""#,
        r#""x""#,
        r#""y""#,
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Location {
    Input,
    Output,
    Nested,
    Items,
    TupleElement,
    CollapsedPrefix,
    CollapsedTail,
    AdditionalProperties,
    AnyOf,
    OneOf,
    TypeListEntry,
    RefServer,
    RefTool,
    RefInput,
    RefOutput,
    RefNode,
}

const LOCATIONS: &[Location] = &[
    Location::Input,
    Location::Output,
    Location::Nested,
    Location::Items,
    Location::TupleElement,
    Location::CollapsedPrefix,
    Location::CollapsedTail,
    Location::AdditionalProperties,
    Location::AnyOf,
    Location::OneOf,
    Location::TypeListEntry,
    Location::RefServer,
    Location::RefTool,
    Location::RefInput,
    Location::RefOutput,
    Location::RefNode,
];

impl Location {
    fn is_union(self) -> bool {
        matches!(self, Self::AnyOf | Self::OneOf | Self::TypeListEntry)
    }

    fn is_output(self) -> bool {
        matches!(self, Self::Output | Self::RefOutput)
    }

    /// The server description and how to wrap the checked value into the property `p`.
    fn server(self, ty: &str, kw: &str, pass: &str) -> String {
        let full = format!("{{{ty}, {kw}}}");
        let plain = format!("{{{ty}}}");
        let reference = r##"{"$ref": "#/$defs/D"}"##.to_string();
        let (mut server_defs, mut tool_defs, mut in_defs, mut out_defs) =
            (String::new(), String::new(), String::new(), String::new());
        let prop = match self {
            Self::Input | Self::Output => full,
            Self::Nested => format!(r#"{{"type": "object", "properties": {{"q": {full}}}}}"#),
            Self::Items => format!(r#"{{"type": "array", "items": {full}}}"#),
            Self::TupleElement => format!(
                r#"{{"type": "array", "prefixItems": [{{"type": "boolean"}}, {full}], "items": false}}"#
            ),
            Self::CollapsedPrefix => {
                format!(r#"{{"type": "array", "prefixItems": [{full}], "items": {plain}}}"#)
            }
            Self::CollapsedTail => {
                format!(r#"{{"type": "array", "prefixItems": [{plain}], "items": {full}}}"#)
            }
            Self::AdditionalProperties => {
                format!(r#"{{"type": "object", "additionalProperties": {full}}}"#)
            }
            Self::AnyOf => format!(r#"{{"anyOf": [{full}, {{"type": "boolean"}}]}}"#),
            Self::OneOf => format!(r#"{{"oneOf": [{full}, {{"type": "boolean"}}]}}"#),
            Self::TypeListEntry => format!(r#"{{"type": [{full}, "boolean"]}}"#),
            Self::RefServer => {
                server_defs = format!(r#""D": {full}"#);
                reference
            }
            Self::RefTool => {
                tool_defs = format!(r#""D": {full}"#);
                reference
            }
            Self::RefInput => {
                in_defs = format!(r#""D": {full}"#);
                reference
            }
            Self::RefOutput => {
                out_defs = format!(r#""D": {full}"#);
                reference
            }
            Self::RefNode => {
                tool_defs = format!(r#""D": {plain}"#);
                format!(r##"{{"$ref": "#/$defs/D", {kw}}}"##)
            }
        };
        let _ = pass;
        let (in_props, out_props) = if self.is_output() {
            (String::new(), format!(r#""p": {prop}"#))
        } else {
            (format!(r#""p": {prop}"#), String::new())
        };
        format!(
            r#"{{"result": {{"$defs": {{{server_defs}}}, "tools": [{{"name": "t", "$defs": {{{tool_defs}}},
            "inputSchema": {{"type": "object", "$defs": {{{in_defs}}}, "properties": {{{in_props}}}}},
            "outputSchema": {{"type": "object", "$defs": {{{out_defs}}}, "properties": {{{out_props}}}}}}}]}}}}"#
        )
    }

    fn wrap(self, value: &str, pass: &str) -> String {
        match self {
            Self::Nested => format!(r#"{{"q": {value}}}"#),
            Self::Items | Self::CollapsedPrefix => format!("[{value}]"),
            Self::TupleElement => format!("[true, {value}]"),
            Self::CollapsedTail => format!("[{pass}, {value}]"),
            Self::AdditionalProperties => format!(r#"{{"extra": {value}}}"#),
            _ => value.to_string(),
        }
    }

    fn run(self, ty: &str, kw: &str, pass: &str, value: &str) -> Result<(), ValidationError> {
        let server = ServerDescription::from_json_str(&self.server(ty, kw, pass))
            .unwrap_or_else(|e| panic!("{self:?} {kw}: {e:?}"));
        let arg = self.wrap(value, pass);
        if self.is_output() {
            let output = Output::from_json_str(&format!(
                r#"{{"result": {{"structuredContent": {{"p": {arg}}}}}}}"#
            ))
            .unwrap_or_else(|e| panic!("{arg}: {e:?}"));
            checked_server_output(&server, "t", &output).map(|_| ())
        } else {
            let input =
                Input::from_json_str(&call_json(&arg)).unwrap_or_else(|e| panic!("{arg}: {e:?}"));
            checked_server_input(&server, &input).map(|_| ())
        }
    }
}

#[test]
fn every_keyword_at_every_location() {
    for (keyword, ty, kw, pass, fail) in KEYWORD_CASES {
        for location in LOCATIONS {
            let ok = location.run(ty, kw, pass, pass);
            assert!(
                ok.is_ok(),
                "{keyword} at {location:?}: {pass} should pass, got {ok:?}"
            );
            let err = location.run(ty, kw, pass, fail);
            if location.is_union() {
                assert_matches!(
                    err,
                    Err(ValidationError::InvalidValueForUnionType),
                    "{keyword} at {location:?}: {fail}"
                );
            } else {
                match err {
                    Err(ValidationError::ConstraintViolated(v)) => {
                        assert_eq!(v.keyword(), *keyword, "{location:?}");
                    }
                    other => panic!("{keyword} at {location:?}: {fail} gave {other:?}"),
                }
            }
        }
    }
}

#[test]
fn boundaries() {
    let schema = r#"{"type": "number", "minimum": 5}"#;
    assert_passes(schema, "5");
    assert_violates(schema, "4.9999", "minimum");
    let schema = r#"{"type": "number", "maximum": 5}"#;
    assert_passes(schema, "5.0");
    assert_violates(schema, "5.0001", "maximum");
    let schema = r#"{"type": "number", "exclusiveMinimum": 5}"#;
    assert_violates(schema, "5e0", "exclusiveMinimum");
    assert_passes(schema, "5.0001");
    let schema = r#"{"type": "number", "exclusiveMaximum": 5}"#;
    assert_violates(schema, "50e-1", "exclusiveMaximum");
    assert_passes(schema, "4.9999");
    let schema = r#"{"type": "integer", "minimum": -3, "maximum": 3}"#;
    assert_passes(schema, "-3");
    assert_passes(schema, "3");
    assert_violates(schema, "-4", "minimum");
    assert_violates(schema, "4", "maximum");
}

#[test]
fn string_lengths_count_unicode_scalar_values() {
    let max1 = r#"{"type": "string", "maxLength": 1}"#;
    assert_passes(max1, r#""é""#);
    assert_passes(max1, r#""\u00e9""#);
    assert_passes(max1, r#""\uD83D\uDE00""#);
    assert_violates(max1, r#""e\u0301""#, "maxLength");
    let min2 = r#"{"type": "string", "minLength": 2}"#;
    assert_passes(min2, r#""e\u0301""#);
    assert_violates(min2, r#""é""#, "minLength");
    assert_violates(min2, r#""\uD83D\uDE00""#, "minLength");
    // A valid enum member and a well-formed formatted string can still be too long.
    let enum_schema = r#"{"type": "string", "enum": ["abc", "a"], "maxLength": 2}"#;
    assert_passes(enum_schema, r#""a""#);
    assert_violates(enum_schema, r#""abc""#, "maxLength");
    assert_matches!(
        check(enum_schema, r#""zz""#),
        Err(ValidationError::InvalidEnumVariant(_))
    );
    let date = r#"{"type": "string", "format": "date", "maxLength": 5}"#;
    assert_violates(date, r#""2025-01-01""#, "maxLength");
    for format in ["date-time", "duration", "ipv4", "ipv6", "decimal"] {
        let schema = format!(r#"{{"type": "string", "format": "{format}", "maxLength": 3}}"#);
        let value = match format {
            "date-time" => r#""2025-11-19T12:11:00""#,
            "duration" => r#""PT1H30M""#,
            "ipv4" => r#""10.0.0.1""#,
            "ipv6" => r#""::ffff:10.0.0.1""#,
            _ => r#""1234.5""#,
        };
        assert_violates(&schema, value, "maxLength");
    }
}

#[test]
fn array_counts_and_uniqueness() {
    let schema = r#"{"type": "array", "minItems": 1, "maxItems": 2}"#;
    assert_violates(schema, "[]", "minItems");
    assert_passes(schema, "[1]");
    assert_passes(schema, "[1, 1]");
    assert_violates(schema, "[1, 2, 3]", "maxItems");
    assert_passes(r#"{"type": "array", "minItems": 0}"#, "[]");
    assert_passes(r#"{"type": "array", "uniqueItems": true}"#, "[]");
    assert_passes(r#"{"type": "array", "uniqueItems": true}"#, "[1]");
    assert_violates(
        r#"{"type": "array", "uniqueItems": true}"#,
        "[1, 1]",
        "uniqueItems",
    );
    assert_passes(r#"{"type": "array", "uniqueItems": false}"#, "[1, 1]");
}

#[test]
fn keywords_ignore_values_of_other_json_types() {
    // (keyword part, values of every other JSON type that would fail it if it applied)
    let cases: &[(&str, &[&str])] = &[
        (r#""minimum": 5"#, &[r#""x""#, "true", "null", "[]", "{}"]),
        (r#""maximum": -5"#, &[r#""x""#, "true", "null", "[]", "{}"]),
        (
            r#""exclusiveMinimum": 5"#,
            &[r#""x""#, "false", "null", "[1]", r#"{"a": 1}"#],
        ),
        (
            r#""exclusiveMaximum": -5"#,
            &[r#""x""#, "false", "null", "[1]", r#"{"a": 1}"#],
        ),
        (r#""minLength": 5"#, &["1", "true", "null", "[]", "{}"]),
        (
            r#""maxLength": 0"#,
            &["12345", "true", "null", "[1, 2]", r#"{"a": "bb"}"#],
        ),
        (r#""minItems": 5"#, &["1", r#""x""#, "true", "null", "{}"]),
        (
            r#""maxItems": 0"#,
            &["1", r#""x""#, "true", "null", r#"{"a": 1}"#],
        ),
        (
            r#""uniqueItems": true"#,
            &["1", r#""xx""#, "true", "null", r#"{"a": 1, "b": 1}"#],
        ),
    ];
    for (kw, values) in cases {
        let schema = format!("{{{kw}}}");
        for value in *values {
            assert_passes(&schema, value);
        }
    }
    assert_passes(r#"{"type": ["integer", "null"], "minimum": 0}"#, "null");
    assert_violates(
        r#"{"type": ["integer", "null"], "minimum": 0}"#,
        "-1",
        "minimum",
    );
    // A strict inner type still rejects its wrong type with the type error.
    assert_matches!(
        check(r#"{"type": "integer", "minimum": 0}"#, r#""x""#),
        Err(ValidationError::InvalidValueForType)
    );
    assert_matches!(
        check(r#"{"type": "string", "minLength": 9}"#, "1"),
        Err(ValidationError::InvalidValueForType)
    );
}

#[test]
fn collapsed_prefix_and_tail_are_distinct() {
    let schema = r#"{"type": "array", "prefixItems": [{"type": "integer", "minimum": 0}], "items": {"type": "integer", "minimum": 10}}"#;
    assert_eq!(
        load(schema)
            .unwrap()
            .tool_descriptions()
            .next()
            .unwrap()
            .inputs()
            .properties()
            .next()
            .unwrap()
            .property_type(),
        &PropertyType::Array {
            element_ty: Box::new(PropertyType::Integer)
        }
    );
    assert_passes(schema, "[1, 10]");
    assert_passes(schema, "[0]");
    assert_passes(schema, "[]");
    assert_violates(schema, "[-1, 10]", "minimum");
    assert_violates(schema, "[1, 9]", "minimum");
    assert_violates(schema, "[1, 10, 9]", "minimum");
}

#[test]
fn uncollapsed_prefix_checks_only_the_array_node() {
    // Integer prefix, string tail: the public type is `Array { Unknown }` and the element schemas
    // are not checked, but the array node's own keywords are.
    let schema = r#"{"type": "array", "prefixItems": [{"type": "integer", "minimum": 0}], "items": {"type": "string", "maxLength": 1}, "maxItems": 2}"#;
    assert_passes(schema, r#"[-1, "long"]"#);
    assert_violates(schema, r#"[-1, "x", "y"]"#, "maxItems");
    // Open (no `items`) and `items: true` too.
    for items in ["", r#", "items": true"#] {
        let schema = format!(
            r#"{{"type": "array", "prefixItems": [{{"type": "integer", "minimum": 0}}]{items}, "uniqueItems": true}}"#
        );
        assert_passes(&schema, "[-1, 2]");
        assert_violates(&schema, "[-1, -1]", "uniqueItems");
    }
}

#[test]
fn collapse_is_decided_by_the_branch_not_the_public_type() {
    // Both children are `Unknown`, so the collapse branch runs and the public type is
    // `Array { Unknown }`; the prefix and tail keywords still apply by index.
    let schema = r#"{"type": "array", "prefixItems": [{"minimum": 5}], "items": {"maximum": 3}}"#;
    assert_violates(schema, "[4]", "minimum");
    assert_violates(schema, "[5, 9]", "maximum");
    assert_passes(schema, "[5, 3]");
    assert_passes(schema, r#"[5, "no number"]"#);
}

#[test]
fn collapsed_objects_with_a_constraint_on_the_prefix_only() {
    // Prefix and tail are both `object` with integer `a`; only the prefix's `a` has a bound.
    let schema = r#"{"type": "array",
        "prefixItems": [{"type": "object", "properties": {"a": {"type": "integer", "minimum": 0}}}],
        "items": {"type": "object", "properties": {"a": {"type": "integer"}}}}"#;
    let server = load(schema).unwrap();
    let prop = server
        .tool_descriptions()
        .next()
        .unwrap()
        .inputs()
        .properties()
        .next()
        .unwrap();
    assert_eq!(
        prop.property_type(),
        &PropertyType::Array {
            element_ty: Box::new(PropertyType::Object {
                properties: vec![Property::new(
                    "a".into(),
                    false,
                    PropertyType::Integer,
                    None
                )],
                additional_properties: None,
            })
        }
    );
    assert_passes(schema, r#"[{"a": 1}, {"a": -1}]"#);
    assert_violates(schema, r#"[{"a": -1}, {"a": 1}]"#, "minimum");
}

#[test]
fn parameter_roots_keep_their_keywords_unread() {
    let server = r#"{"name": "t", "inputSchema": {"type": "object", "maxProperties": 0, "const": {"z": 1}, "minimum": "not even a number", "properties": {"p": {"type": "integer"}}}}"#;
    let tool = ToolDescription::from_json_str(server).unwrap();
    let input = Input::from_json_str(&call_json("7")).unwrap();
    assert!(checked_input(&tool, &input, HashMap::new()).is_ok());
}

#[test]
fn shadowed_definitions_use_the_innermost_scope() {
    let server = r##"{"result": {"$defs": {"D": {"type": "integer", "minimum": 0}}, "tools": [
        {"name": "t", "$defs": {"D": {"type": "integer", "minimum": 10}},
         "inputSchema": {"type": "object", "$defs": {"D": {"type": "integer", "minimum": 20}},
                         "properties": {"p": {"$ref": "#/$defs/D"}}},
         "outputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/D"}}}},
        {"name": "u", "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/D"}}}}]}}"##;
    let server = ServerDescription::from_json_str(server).unwrap();
    let input = |tool: &str, arg: &str| {
        Input::from_json_str(&format!(
            r#"{{"params": {{"name": "{tool}", "arguments": {{"p": {arg}}}}}}}"#
        ))
        .unwrap()
    };
    let output = |arg: &str| {
        Output::from_json_str(&format!(
            r#"{{"result": {{"structuredContent": {{"p": {arg}}}}}}}"#
        ))
        .unwrap()
    };
    // Input scope (20) shadows tool scope (10), which shadows server scope (0).
    assert_matches!(
        checked_server_input(&server, &input("t", "15")),
        Err(ValidationError::ConstraintViolated(_))
    );
    assert!(checked_server_input(&server, &input("t", "20")).is_ok());
    // Output has no definition of its own: the tool's (10) applies.
    assert_matches!(
        checked_server_output(&server, "t", &output("5")),
        Err(ValidationError::ConstraintViolated(_))
    );
    assert!(checked_server_output(&server, "t", &output("10")).is_ok());
    // Another tool sees only the server definition (0).
    assert!(checked_server_input(&server, &input("u", "0")).is_ok());
    assert_matches!(
        checked_server_input(&server, &input("u", "-1")),
        Err(ValidationError::ConstraintViolated(_))
    );
}

#[test]
fn constraint_on_ref_node_and_definition_both_apply() {
    let tool = r##"{"name": "t", "$defs": {"D": {"type": "integer", "maximum": 10}},
        "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/D", "minimum": 5}}}}"##;
    let tool = ToolDescription::from_json_str(tool).unwrap();
    let run = |arg: &str| {
        checked_input(
            &tool,
            &Input::from_json_str(&call_json(arg)).unwrap(),
            HashMap::new(),
        )
    };
    assert!(run("5").is_ok());
    assert!(run("10").is_ok());
    assert_matches!(run("4"), Err(ValidationError::ConstraintViolated(v)) if v.keyword() == "minimum");
    assert_matches!(run("11"), Err(ValidationError::ConstraintViolated(v)) if v.keyword() == "maximum");
}

#[test]
fn caller_definitions_from_public_constructors_are_unconstrained() {
    // `PropertyTypeDef::new` has no JSON Schema, so its definition checks types only.
    let tool = r##"{"name": "t", "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/D", "maximum": 1}}}}"##;
    let tool = ToolDescription::from_json_str(tool).unwrap();
    let defs = HashMap::from([(
        "D".into(),
        PropertyTypeDef::new("D".into(), PropertyType::Integer, None),
    )]);
    let input = Input::from_json_str(&call_json("1")).unwrap();
    assert!(checked_input(&tool, &input, defs.clone()).is_ok());
    let input = Input::from_json_str(&call_json("2")).unwrap();
    assert_matches!(
        checked_input(&tool, &input, defs),
        Err(ValidationError::ConstraintViolated(_))
    );
}

// ------------------------------------------------------------------------------------------------
// First match in unions
// ------------------------------------------------------------------------------------------------

#[test]
fn first_match_in_unions() {
    let schema = r#"{"oneOf": [{"type": "integer"}, {"type": "number"}]}"#;
    assert_eq!(union_index(&check(schema, "5")), Some(0));
    assert_eq!(union_index(&check(schema, "5.5")), Some(1));
    assert_matches!(
        check(schema, r#""x""#),
        Err(ValidationError::InvalidValueForUnionType)
    );

    let objects = r#"{"oneOf": [
        {"type": "object", "properties": {"kind": {"type": "string", "const": "a"}}, "required": ["kind"]},
        {"type": "object", "properties": {"kind": {"type": "string"}}, "required": ["kind"]}]}"#;
    assert_eq!(union_index(&check(objects, r#"{"kind": "a"}"#)), Some(0));
    assert_eq!(union_index(&check(objects, r#"{"kind": "b"}"#)), Some(1));

    let refs = r##"{"name": "t", "$defs": {
        "A": {"type": "object", "properties": {"kind": {"type": "string", "const": "a"}}, "required": ["kind"]},
        "B": {"type": "object", "properties": {"kind": {"type": "string"}}, "required": ["kind"]},
        "Even": {"type": "integer", "multipleOf": 2},
        "Small": {"type": "integer", "maximum": 3}},
        "inputSchema": {"type": "object", "properties": {
            "p": {"oneOf": [{"$ref": "#/$defs/A"}, {"$ref": "#/$defs/B"}]},
            "n": {"oneOf": [{"$ref": "#/$defs/Even"}, {"$ref": "#/$defs/Small"}]}}}}"##;
    let tool = ToolDescription::from_json_str(refs).unwrap();
    let run = |name: &str, arg: &str| {
        checked_input(
            &tool,
            &Input::from_json_str(&format!(
                r#"{{"params": {{"name": "t", "arguments": {{"{name}": {arg}}}}}}}"#
            ))
            .unwrap(),
            HashMap::new(),
        )
        .map(|typed| typed.get_arg(name).cloned().unwrap_or(TypedValue::Null))
    };
    assert_eq!(union_index(&run("p", r#"{"kind": "a"}"#)), Some(0));
    assert_eq!(union_index(&run("p", r#"{"kind": "b"}"#)), Some(1));
    // `multipleOf` is not checked, so 3 is accepted by the first alternative.
    assert_eq!(union_index(&run("n", "3")), Some(0));
}

fn union_alternatives(prop: &Property) -> &[CheckedType] {
    match &*prop.checked {
        CheckedType::Union { types } => types,
        other => panic!("expected a union, got {other:?}"),
    }
}

#[test]
fn union_stops_after_the_first_success() {
    for schema in [
        r#"{"oneOf": [{"type": "object", "properties": {"kind": {"type": "string", "const": "a"}}}, {"type": "object", "properties": {"kind": {"type": "string"}}}]}"#,
        r#"{"anyOf": [{"type": "integer", "minimum": 0}, {"type": "integer"}]}"#,
    ] {
        let server = load(schema).unwrap();
        let tool = server.tool_descriptions().next().unwrap();
        let prop = tool.inputs().properties().next().unwrap();
        let second = std::ptr::from_ref(&union_alternatives(prop)[1]) as usize;
        let arg = if schema.contains("kind") {
            r#"{"kind": "a"}"#
        } else {
            "1"
        };
        visits::log();
        let result = checked_server_input(&server, &Input::from_json_str(&call_json(arg)).unwrap());
        let log = visits::take_log();
        assert_matches!(
            result.map(|t| t.get_arg("p").cloned()),
            Ok(Some(TypedValue::Union { index: 0, .. }))
        );
        assert!(!log.is_empty());
        assert!(!log.contains(&second), "second alternative was visited");
        // Control: a value only the second accepts does visit it.
        let arg = if schema.contains("kind") {
            r#"{"kind": "b"}"#
        } else {
            "-1"
        };
        visits::log();
        let _ = checked_server_input(&server, &Input::from_json_str(&call_json(arg)).unwrap());
        assert!(visits::take_log().contains(&second));
    }
}

#[test]
fn branch_priority() {
    // `type`, then `anyOf`, then `oneOf`, then `$ref`, whatever the member order.
    let members = [
        r#""type": "integer""#,
        r#""anyOf": [{"type": "boolean"}]"#,
        r#""oneOf": [{"type": "string"}]"#,
        r##""$ref": "#/$defs/N""##,
    ];
    let values = ["5", "true", r#""s""#, "null"];
    for reversed in [false, true] {
        for first in 0..members.len() {
            let mut present: Vec<&str> = members.iter().skip(first).copied().collect();
            if reversed {
                present.reverse();
            }
            let tool = format!(
                r##"{{"name": "t", "$defs": {{"N": {{"type": "null"}}}}, "inputSchema": {{"type": "object", "properties": {{"p": {{{}}}}}}}}}"##,
                present.join(", ")
            );
            let tool = ToolDescription::from_json_str(&tool).unwrap();
            for (i, value) in values.iter().enumerate() {
                let result = checked_input(
                    &tool,
                    &Input::from_json_str(&call_json(value)).unwrap(),
                    HashMap::new(),
                );
                assert_eq!(
                    result.is_ok(),
                    i == first,
                    "winner {first} reversed {reversed} value {value}"
                );
            }
        }
    }
}

#[test]
fn a_constraint_can_move_the_match_to_a_later_alternative() {
    let alternatives = r#"[{"type": "integer", "minimum": 10}, {"type": "integer"}]"#;
    for schema in [
        format!(r#"{{"anyOf": {alternatives}}}"#),
        format!(r#"{{"oneOf": {alternatives}}}"#),
        format!(r#"{{"type": {alternatives}}}"#),
    ] {
        assert_eq!(union_index(&check(&schema, "5")), Some(1), "{schema}");
        assert_eq!(union_index(&check(&schema, "10")), Some(0), "{schema}");
    }
    // A keyword on the union itself is checked once, after the first match, and never retries.
    let schema = r#"{"type": ["integer", "number"], "minimum": 10}"#;
    assert_violates(schema, "5", "minimum");
    assert_eq!(union_index(&check(schema, "10")), Some(0));
    assert_eq!(union_index(&check(schema, "10.5")), Some(1));
}

#[test]
fn keywords_on_a_type_list_wrap_the_union_once() {
    // The `array` and `object` entries are built from the containing schema, but its
    // keywords apply to the union, not inside those alternatives.
    let schema = r#"{"type": ["array", "null"], "maxItems": 1}"#;
    assert_violates(schema, "[1, 2]", "maxItems");
    assert_eq!(union_index(&check(schema, "[1]")), Some(0));
    assert_eq!(union_index(&check(schema, "null")), Some(1));

    let schema = r#"{"type": ["object", "null"], "properties": {"a": {"type": "integer"}}, "const": {"a": 1}}"#;
    assert_violates(schema, r#"{"a": 2}"#, "const");
    assert_violates(schema, "null", "const");
    assert_eq!(union_index(&check(schema, r#"{"a": 1}"#)), Some(0));

    // The children of the containing schema keep their own keywords.
    let schema =
        r#"{"type": ["array", "null"], "items": {"type": "integer", "minimum": 0}, "minItems": 1}"#;
    assert_matches!(
        check(schema, "[-1]"),
        Err(ValidationError::InvalidValueForUnionType)
    );
    assert_violates(schema, "[]", "minItems");
}

// ------------------------------------------------------------------------------------------------
// Malformed keywords, error variant, precedence
// ------------------------------------------------------------------------------------------------

#[test]
fn malformed_keywords_fail_to_load() {
    for keyword in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        for bad in [r#""5""#, "null", "[]", "{}"] {
            assert_load_error_names(
                &format!(r#"{{"type": "number", "{keyword}": {bad}}}"#),
                keyword,
            );
        }
    }
    assert_load_error_names(r#"{"type": "number", "minimum": true}"#, "minimum");
    assert_load_error_names(r#"{"type": "number", "maximum": false}"#, "maximum");
    for keyword in ["minLength", "maxLength", "minItems", "maxItems"] {
        for bad in [
            "-1",
            "0.1",
            "18446744073709551616",
            "1e20",
            "2e19",
            "-2",
            r#""2""#,
            "null",
            "true",
            "1.5e0",
            "1e-1",
        ] {
            assert_load_error_names(&format!(r#"{{"{keyword}": {bad}}}"#), keyword);
        }
    }
    for bad in [r#""yes""#, "1", "null", "[]"] {
        assert_load_error_names(&format!(r#"{{"uniqueItems": {bad}}}"#), "uniqueItems");
    }
}

#[test]
fn count_spellings() {
    for two in ["2", "2.0", "2e0", "2E0", "20e-1", "0.2e1", "2.000E+0"] {
        let schema = format!(r#"{{"type": "string", "minLength": {two}}}"#);
        assert_passes(&schema, r#""ab""#);
        assert_violates(&schema, r#""a""#, "minLength");
    }
    for zero in ["0", "-0", "0e5", "0.0", "-0.0E-9"] {
        let schema = format!(r#"{{"type": "array", "maxItems": {zero}}}"#);
        assert_passes(&schema, "[]");
        assert_violates(&schema, "[1]", "maxItems");
    }
    for max in ["18446744073709551615", "1e19", "1.8446744073709551615e19"] {
        assert_passes(
            &format!(r#"{{"type": "string", "maxLength": {max}}}"#),
            r#""x""#,
        );
    }
}

#[test]
fn draft04_boolean_exclusive_bounds_are_ignored() {
    // `"exclusiveMinimum": true` is the draft-04 / OpenAPI 3.0 form. It loads and is not
    // checked; `minimum` stays inclusive.
    let schema = r#"{"type": "integer", "minimum": 0, "exclusiveMinimum": true}"#;
    assert_passes(schema, "0");
    assert_violates(schema, "-1", "minimum");
    let schema = r#"{"type": "integer", "maximum": 0, "exclusiveMaximum": false}"#;
    assert_passes(schema, "0");
    assert_violates(schema, "1", "maximum");
    assert_passes(r#"{"exclusiveMaximum": true}"#, "1e400");
    assert_load_error_names(
        r#"{"type": "integer", "exclusiveMinimum": "true"}"#,
        "exclusiveMinimum",
    );
}

#[test]
fn only_visited_schemas_are_checked_at_load() {
    // A prefix child is parsed even when the public collapse decision discards it.
    assert_load_error_names(
        r#"{"type": "array", "prefixItems": [{"type": "integer", "minimum": "x"}], "items": {"type": "string"}}"#,
        "minimum",
    );
    assert_load_error_names(
        r#"{"type": "array", "prefixItems": [{"type": "integer", "minimum": "x"}]}"#,
        "minimum",
    );
    // A sibling branch the parser does not visit adds no error.
    assert!(load(r#"{"type": "integer", "anyOf": [{"minimum": "x"}]}"#).is_ok());
    assert!(load(
        r##"{"anyOf": [{"type": "integer"}], "$ref": "#/$defs/X", "oneOf": [{"maxItems": -1}]}"##
    )
    .is_ok());
    assert!(load(
        r#"{"type": "integer", "items": {"minimum": "x"}, "properties": {"a": {"maxLength": -1}}}"#
    )
    .is_ok());
    // A keyword on a visited node is checked whatever its type.
    assert_load_error_names(r#"{"type": "boolean", "maxLength": -1}"#, "maxLength");
    assert_load_error_names(
        r#"{"anyOf": [{"type": "integer"}], "minItems": 0.5}"#,
        "minItems",
    );
}

#[test]
fn error_precedence() {
    // An inner type error wins over the node's own constraint.
    let schema =
        r#"{"type": "object", "properties": {"a": {"type": "integer"}}, "const": {"a": 1}}"#;
    assert_matches!(
        check(schema, r#"{"a": "x"}"#),
        Err(ValidationError::InvalidValueForType)
    );
    // A failing child constraint is reported before the parent's.
    let schema = r#"{"type": "array", "items": {"type": "integer", "minimum": 0}, "maxItems": 1}"#;
    assert_violates(schema, "[-1, -2]", "minimum");
    // Several failing keywords on one node: the first in the documented order.
    let schema = r#"{"const": 7, "maximum": 1, "minimum": 5}"#;
    assert_violates(schema, "3", "minimum");
    assert_violates(schema, "6", "maximum");
    let schema = r#"{"const": [], "uniqueItems": true, "maxItems": 1, "minItems": 3}"#;
    assert_violates(schema, "[1, 1]", "minItems");
    let schema = r#"{"const": "abc", "maxLength": 1, "minLength": 3}"#;
    assert_violates(schema, r#""ab""#, "minLength");
    assert_violates(schema, r#""abcd""#, "maxLength");
    // Every alternative failing a constraint is the union error.
    let schema =
        r#"{"anyOf": [{"type": "integer", "minimum": 10}, {"type": "string", "minLength": 5}]}"#;
    assert_matches!(
        check(schema, "5"),
        Err(ValidationError::InvalidValueForUnionType)
    );
}

// ------------------------------------------------------------------------------------------------
// Public equality, hashing and Debug ignore the checked tree
// ------------------------------------------------------------------------------------------------

/// Records every `Hasher` write so two hashes can be compared write by write.
#[derive(Default)]
struct RecordingHasher(Vec<Vec<u8>>);

impl Hasher for RecordingHasher {
    fn finish(&self) -> u64 {
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.push(bytes.to_vec());
    }
}

fn hash_writes<T: Hash>(value: &T) -> Vec<Vec<u8>> {
    let mut hasher = RecordingHasher::default();
    value.hash(&mut hasher);
    hasher.0
}

fn parsed_property(schema: &str) -> Property {
    let mut parser = JsonParser::new(schema);
    let value = parser.get_value().unwrap();
    crate::deserializer::test_property_from_json_value(&value, "p".into(), true).unwrap()
}

/// Mirrors of the public structs with the derives they had before `checked` existed.
mod mirror {
    use crate::description::PropertyType;
    use smol_str::SmolStr;

    #[derive(Debug, Hash)]
    pub(super) struct Property {
        pub(super) name: SmolStr,
        pub(super) description: Option<String>,
        pub(super) required: bool,
        pub(super) prop_type: PropertyType,
    }

    #[derive(Debug)]
    #[expect(dead_code, reason = "The fields are read through `Debug` only.")]
    pub(super) struct PropertyTypeDef {
        pub(super) name: SmolStr,
        pub(super) prop_type: PropertyType,
        pub(super) description: Option<String>,
    }
}

#[test]
fn constraints_are_invisible_to_property_equality_hash_and_debug() {
    let low = parsed_property(r#"{"type": "integer", "minimum": 0, "description": "d"}"#);
    let high = parsed_property(r#"{"type": "integer", "minimum": 10, "description": "d"}"#);
    // Validation tells them apart.
    let validate = |prop: &Property| {
        let tool = ToolDescription::new(
            "t".into(),
            Parameters::new(vec![prop.clone()], HashMap::new()),
            Parameters::new(Vec::new(), HashMap::new()),
            HashMap::new(),
            None,
        );
        checked_input(
            &tool,
            &Input::from_json_str(&call_json("5")).unwrap(),
            HashMap::new(),
        )
        .is_ok()
    };
    assert!(validate(&low));
    assert!(!validate(&high));
    // Equality, hashing and Debug do not.
    assert_eq!(low, high);
    assert_eq!(high, low);
    assert_eq!(hash_writes(&low), hash_writes(&high));
    let set = HashSet::from([low.clone()]);
    assert!(set.contains(&high));
    assert_eq!(format!("{low:?}"), format!("{high:?}"));
    // Byte-identical to the derived impls over the public fields.
    let as_mirror = |p: &Property| mirror::Property {
        name: p.name.clone(),
        description: p.description.clone(),
        required: p.required,
        prop_type: p.prop_type.clone(),
    };
    assert_eq!(format!("{low:?}"), format!("{:?}", as_mirror(&low)));
    assert_eq!(format!("{low:#?}"), format!("{:#?}", as_mirror(&low)));
    assert_eq!(hash_writes(&low), hash_writes(&as_mirror(&low)));
    assert!(!format!("{low:?}").contains("checked"));
    // Every public field still counts.
    let base = Property::new("p".into(), true, PropertyType::Integer, Some("d".into()));
    assert_eq!(base, low);
    assert_ne!(
        base,
        Property::new("q".into(), true, PropertyType::Integer, Some("d".into()))
    );
    assert_ne!(
        base,
        Property::new("p".into(), false, PropertyType::Integer, Some("d".into()))
    );
    assert_ne!(
        base,
        Property::new("p".into(), true, PropertyType::Number, Some("d".into()))
    );
    assert_ne!(
        base,
        Property::new("p".into(), true, PropertyType::Integer, None)
    );
}

#[test]
fn constraints_are_invisible_to_type_def_debug() {
    let tool = r#"{"name": "t", "$defs": {"D": {"type": "integer", "minimum": 0, "description": "dd"}}, "inputSchema": {"type": "object"}}"#;
    let tool = ToolDescription::from_json_str(tool).unwrap();
    let def = tool.type_definitions().next().unwrap();
    assert_matches!(*def.checked, CheckedType::Constrained { .. });
    let mirror = mirror::PropertyTypeDef {
        name: def.name.clone(),
        prop_type: def.prop_type.clone(),
        description: def.description.clone(),
    };
    assert_eq!(format!("{def:?}"), format!("{mirror:?}"));
    assert_eq!(format!("{def:#?}"), format!("{mirror:#?}"));
}

#[test]
fn plain_checked_type_keeps_union_order() {
    let ty = PropertyType::Union {
        types: vec![
            PropertyType::String,
            PropertyType::Integer,
            PropertyType::Null,
        ],
    };
    assert_matches!(
        CheckedType::plain(&ty),
        CheckedType::Union { types } if matches!(types.as_slice(), [CheckedType::String, CheckedType::Integer, CheckedType::Null])
    );
}

// ------------------------------------------------------------------------------------------------
// Cost
// ------------------------------------------------------------------------------------------------

#[test]
fn unique_items_cost_is_n_log_n() {
    // 4,096 distinct fixed-width strings in a deterministic shuffle.
    let mut items: Vec<Value> = (0..4096)
        .map(|i| Value::String(format!("{i:08}").into()))
        .collect();
    let mut rng = Rng(42);
    for i in (1..items.len()).rev() {
        let j = rng.below(i as u64 + 1) as usize;
        items.swap(i, j);
    }
    let _ = counters::take();
    assert_eq!(Instances::default().has_duplicate(&items), Ok(false));
    let (keys, comparisons) = counters::take();
    assert_eq!(keys, 4096);
    assert!(comparisons <= 8 * 4096 * 12, "{comparisons} comparisons");
    assert!(comparisons >= 4095, "{comparisons} comparisons");
    // A duplicate near the end is found.
    items.push(items[17].clone());
    assert_eq!(Instances::default().has_duplicate(&items), Ok(true));
    let _ = counters::take();
}

#[test]
fn deep_recursive_ref_with_max_items_validates_linearly() {
    let tool = r##"{"name": "t", "$defs": {"T": {"type": "array", "items": {"$ref": "#/$defs/T"}, "maxItems": 5}},
        "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/T"}}}}"##;
    let tool = ToolDescription::from_json_str(tool).unwrap();
    let depth = 200;
    let arg = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    let input = Input::from_json_str(&call_json(&arg)).unwrap();
    let _ = visits::take();
    let _ = counters::take();
    let start = std::time::Instant::now();
    assert!(checked_input(&tool, &input, HashMap::new()).is_ok());
    let elapsed = start.elapsed();
    // Three nodes per level (`$ref`, the constrained wrapper, the array) in each phase, no
    // equality keys.
    let visited = visits::take();
    assert!(
        visited.phase1 <= 3 * depth as u64 + 3 && visited.phase2 <= 3 * depth as u64 + 3,
        "{visited:?} for depth {depth}"
    );
    assert_eq!(counters::take(), (0, 0));
    assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
    // One level too wide still fails at that level.
    let wide = format!("[{}]", vec!["[]"; 6].join(","));
    let input = Input::from_json_str(&call_json(&wide)).unwrap();
    assert_matches!(
        checked_input(&tool, &input, HashMap::new()),
        Err(ValidationError::ConstraintViolated(v)) if v.keyword() == "maxItems"
    );
}
