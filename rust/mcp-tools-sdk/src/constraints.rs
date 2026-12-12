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

//! Crate-private representation of the JSON Schema value keywords that the validator checks
//! (`minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `minLength`, `maxLength`,
//! `minItems`, `maxItems`, `uniqueItems` and `const`).
//!
//! The public [`PropertyType`] tree is unchanged. The deserializer builds a [`CheckedType`] tree
//! beside it, and only the validator reads that tree.

use crate::data::Value;
use crate::description::PropertyType;
use crate::err::{ContentType, DeserializationError};
use crate::parser::json_value::{LocatedString, LocatedValue};

use linked_hash_map::LinkedHashMap;
use smol_str::SmolStr;

use crate::validation::AddrBuild;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;

/// The validator's view of a schema node: the same type rules as [`PropertyType`], plus the value
/// constraints of each node that declared any.
///
/// Each node is built once, when its schema object is parsed, and is never copied: it has no
/// `Clone`. A node reachable from two owners (an object property's [`Property`] and its parent's
/// [`CheckedProperty`]) is shared through `Arc`; every other child is owned by its one parent.
///
/// [`Property`]: crate::description::Property
#[derive(Debug)]
pub(crate) enum CheckedType {
    Unknown,
    Bool,
    Integer,
    Float,
    Number,
    String,
    Decimal,
    Datetime,
    Duration,
    IpAddr,
    Null,
    Enum {
        variants: Vec<SmolStr>,
    },
    /// An array. Element `i` is checked against `prefix[i]` when `i < prefix.len()`, else against
    /// `element`. `prefix` is non-empty only for a `prefixItems` schema that collapsed to an array.
    Array {
        element: Box<CheckedType>,
        prefix: Vec<CheckedType>,
    },
    Tuple {
        types: Vec<CheckedType>,
    },
    Union {
        types: Vec<CheckedType>,
    },
    Object {
        properties: Vec<CheckedProperty>,
        additional: Option<Box<CheckedType>>,
    },
    Ref {
        name: SmolStr,
    },
    /// A node that declared value constraints. `inner` is validated first, then the constraints are
    /// checked against the raw value. The constraints are boxed to keep this enum small, because
    /// the loader returns it from every level of its recursion.
    Constrained {
        inner: Box<CheckedType>,
        constraints: Box<Constraints>,
    },
}

/// A property of a [`CheckedType::Object`]. Its type is the same allocation as the `checked` tree
/// of the [`Property`](crate::description::Property) it was built from.
#[derive(Debug)]
pub(crate) struct CheckedProperty {
    pub(crate) name: SmolStr,
    pub(crate) required: bool,
    pub(crate) ty: Arc<CheckedType>,
}

impl CheckedType {
    /// The `CheckedType` of a public `PropertyType`, for the public constructors, which have no
    /// JSON Schema to read keywords from. Union alternatives keep their order. New nodes are built
    /// only down to the first `Property` on each path: each property of an object shares its own
    /// `checked` tree, so a property keeps the checks its schema declared wherever it is placed,
    /// and building a nested tree bottom-up costs linear time in total.
    #[inline(never)]
    pub(crate) fn plain(ty: &PropertyType) -> Self {
        #[cfg(test)]
        node_counter::built();
        match ty {
            PropertyType::Unknown => Self::Unknown,
            PropertyType::Bool => Self::Bool,
            PropertyType::Integer => Self::Integer,
            PropertyType::Float => Self::Float,
            PropertyType::Number => Self::Number,
            PropertyType::String => Self::String,
            PropertyType::Decimal => Self::Decimal,
            PropertyType::Datetime => Self::Datetime,
            PropertyType::Duration => Self::Duration,
            PropertyType::IpAddr => Self::IpAddr,
            PropertyType::Null => Self::Null,
            PropertyType::Enum { variants } => Self::Enum {
                variants: variants.clone(),
            },
            PropertyType::Array { element_ty } => Self::Array {
                element: Box::new(Self::plain(element_ty)),
                prefix: Vec::new(),
            },
            PropertyType::Tuple { types } => Self::Tuple {
                types: types.iter().map(Self::plain).collect(),
            },
            PropertyType::Union { types } => Self::Union {
                types: types.iter().map(Self::plain).collect(),
            },
            PropertyType::Object {
                properties,
                additional_properties,
            } => Self::Object {
                properties: properties
                    .iter()
                    .map(|prop| CheckedProperty {
                        name: prop.name.clone(),
                        required: prop.required,
                        ty: Arc::clone(&prop.checked),
                    })
                    .collect(),
                additional: additional_properties
                    .as_ref()
                    .map(|ty| Box::new(Self::plain(ty))),
            },
            PropertyType::Ref { name } => Self::Ref { name: name.clone() },
        }
    }

    /// Wrap `self` in the value constraints the schema object `map` declares, if it declares any.
    /// Kept out of line, so that its locals are not part of the loader's recursive frames.
    #[inline(never)]
    pub(crate) fn constrained_by(
        self,
        map: &LinkedHashMap<LocatedString, LocatedValue>,
    ) -> Result<Self, DeserializationError> {
        Ok(match Constraints::from_schema(map)? {
            Some(constraints) => {
                #[cfg(test)]
                node_counter::built();
                Self::Constrained {
                    inner: Box::new(self),
                    constraints: Box::new(constraints),
                }
            }
            None => self,
        })
    }
}

/// Test-only count of `CheckedType` nodes built by the loader and the public constructors, so a
/// test can show that validation builds none and that loading builds a bounded number.
#[cfg(test)]
pub(crate) mod node_counter {
    use std::cell::Cell;

    thread_local! {
        static BUILT: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn built() {
        BUILT.with(|c| c.set(c.get() + 1));
    }

    /// The number of nodes built on this thread so far.
    pub(crate) fn get() -> u64 {
        BUILT.with(Cell::get)
    }
}

// ------------------------------------------------------------------------------------------------
// Exact numbers
// ------------------------------------------------------------------------------------------------

/// Why a JSON number token has no [`ExactNumber`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NumberError {
    /// Not a JSON number token. The SDK tokenizer never produces one.
    Malformed,
    /// Nonzero, and its normalized exponent does not fit in an `i64`.
    OutOfRange,
}

/// A JSON number, exactly, as `sign × digits × 10^exponent` in a normal form: zero has one
/// representation, and a nonzero number has no leading or trailing zero digits. Two tokens denote
/// the same number exactly when their `ExactNumber`s are equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExactNumber {
    Zero,
    NonZero {
        negative: bool,
        /// ASCII digits; the first and the last are not `0`.
        digits: Box<str>,
        exponent: i64,
    },
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn len_i128(s: &str) -> i128 {
    i128::try_from(s.len()).unwrap_or(i128::MAX)
}

impl ExactNumber {
    /// Parse a JSON number token without expanding its exponent.
    pub(crate) fn parse(token: &str) -> Result<Self, NumberError> {
        let (negative, unsigned) = match token.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, token),
        };
        let (mantissa, written_exponent) = match unsigned.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, Some(exponent)),
            None => (unsigned, None),
        };
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((int_part, frac_part)) => {
                if !is_digits(frac_part) {
                    return Err(NumberError::Malformed);
                }
                (int_part, frac_part)
            }
            None => (mantissa, ""),
        };
        if !is_digits(int_part) || (int_part.len() > 1 && int_part.starts_with('0')) {
            return Err(NumberError::Malformed);
        }
        if let Some(exponent) = written_exponent {
            let exponent_digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            if !is_digits(exponent_digits) {
                return Err(NumberError::Malformed);
            }
        }

        let digits: String = int_part.chars().chain(frac_part.chars()).collect();
        let significant = digits.trim_start_matches('0');
        if significant.is_empty() {
            // Every spelling of zero is the same number, whatever its sign or exponent.
            return Ok(Self::Zero);
        }
        let trimmed = significant.trim_end_matches('0');
        let trailing_zeros = significant.len() - trimmed.len();

        let written: i128 = match written_exponent {
            // Digits that do not fit an i128 put a nonzero number out of range whatever the
            // adjustment below, which is bounded by the token length.
            Some(exponent) => exponent.parse().map_err(|_| NumberError::OutOfRange)?,
            None => 0,
        };
        // e = written exponent - fractional digit count + trailing zero count, in checked i128.
        let exponent = written
            .checked_sub(len_i128(frac_part))
            .and_then(|e| e.checked_add(i128::try_from(trailing_zeros).ok()?))
            .ok_or(NumberError::OutOfRange)?;
        let exponent = i64::try_from(exponent).map_err(|_| NumberError::OutOfRange)?;
        Ok(Self::NonZero {
            negative,
            digits: trimmed.into(),
            exponent,
        })
    }

    fn sign(&self) -> i8 {
        match self {
            Self::Zero => 0,
            Self::NonZero { negative: true, .. } => -1,
            Self::NonZero {
                negative: false, ..
            } => 1,
        }
    }
}

impl Ord for ExactNumber {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.sign().cmp(&other.sign()) {
            Ordering::Equal => (),
            unequal => return unequal,
        }
        match (self, other) {
            (
                Self::NonZero {
                    negative,
                    digits: left,
                    exponent: left_exp,
                },
                Self::NonZero {
                    digits: right,
                    exponent: right_exp,
                    ..
                },
            ) => {
                // The position of the leading digit decides; on a tie the digit strings do. With no
                // trailing zeros, a string that is a proper prefix of the other is the smaller one,
                // which is what padding the shorter coefficient with zeros gives.
                let left_mag = i128::from(*left_exp) + len_i128(left);
                let right_mag = i128::from(*right_exp) + len_i128(right);
                let magnitude = left_mag
                    .cmp(&right_mag)
                    .then_with(|| left.as_bytes().cmp(right.as_bytes()));
                if *negative {
                    magnitude.reverse()
                } else {
                    magnitude
                }
            }
            _ => Ordering::Equal,
        }
    }
}

impl PartialOrd for ExactNumber {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parse a count keyword (`minLength`, `maxLength`, `minItems`, `maxItems`): any spelling of a
/// mathematical integer in `0..=u64::MAX`.
fn count_of_number(num: &ExactNumber) -> Option<u64> {
    match num {
        ExactNumber::Zero => Some(0),
        ExactNumber::NonZero {
            negative: false,
            digits,
            exponent,
        } if *exponent >= 0 => {
            let width = usize::try_from(*exponent)
                .ok()
                .and_then(|e| e.checked_add(digits.len()))?;
            if width > 20 {
                return None;
            }
            let mut text = String::with_capacity(width);
            text.push_str(digits);
            text.extend(std::iter::repeat_n('0', width - digits.len()));
            text.parse().ok()
        }
        ExactNumber::NonZero { .. } => None,
    }
}

// ------------------------------------------------------------------------------------------------
// JSON equality keys
// ------------------------------------------------------------------------------------------------

/// A type-tagged key for JSON equality, here the key of a `const` argument, built at load. Scalar
/// types stay distinct, strings are decoded, arrays keep their order, objects are sorted by member
/// name, and numbers are compared exactly. The derived order is a total order consistent with that
/// equality. Instance values get a [`ValueKey`] instead, which compares with this type through
/// [`ValueKey::same_as`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum JsonKey {
    Null,
    Bool(bool),
    Number(ExactNumber),
    String(SmolStr),
    Array(Vec<JsonKey>),
    Object(Vec<(SmolStr, JsonKey)>),
}

impl JsonKey {
    /// The key of a schema value (the argument of `const`). Fails when any number in it is out of
    /// range.
    fn of_located(val: &LocatedValue) -> Result<Self, NumberError> {
        if val.is_null() {
            Ok(Self::Null)
        } else if let Some(b) = val.get_bool() {
            Ok(Self::Bool(b))
        } else if let Some(num) = val.get_numeric_str() {
            Ok(Self::Number(ExactNumber::parse(num)?))
        } else if let Some(s) = val.get_smolstr() {
            Ok(Self::String(s))
        } else if let Some(items) = val.get_array() {
            Ok(Self::Array(
                items
                    .iter()
                    .map(Self::of_located)
                    .collect::<Result<_, _>>()?,
            ))
        } else if let Some(members) = val.get_object() {
            let mut members = members
                .iter()
                .map(|(name, member)| Ok((name.to_smolstr(), Self::of_located(member)?)))
                .collect::<Result<Vec<_>, _>>()?;
            members.sort_by(|left, right| left.0.cmp(&right.0));
            Ok(Self::Object(members))
        } else {
            Err(NumberError::Malformed)
        }
    }
}

/// The equality key of an instance value. It has the same equality as [`JsonKey`], but its
/// children are shared, so the key of a value reuses the keys of its elements and members.
/// [`Instances`] builds at most one per instance node and call.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ValueKey {
    Null,
    Bool(bool),
    Number(ExactNumber),
    String(SmolStr),
    Array(Vec<Rc<ValueKey>>),
    Object(Vec<(SmolStr, Rc<ValueKey>)>),
}

impl ValueKey {
    /// Whether this instance key and the schema key `expected` (the argument of `const`) are the
    /// same JSON value. Stops at the first difference, so it walks at most the smaller key.
    pub(crate) fn same_as(&self, expected: &JsonKey) -> bool {
        match (self, expected) {
            (Self::Null, JsonKey::Null) => true,
            (Self::Bool(left), JsonKey::Bool(right)) => left == right,
            (Self::Number(left), JsonKey::Number(right)) => left == right,
            (Self::String(left), JsonKey::String(right)) => left == right,
            (Self::Array(left), JsonKey::Array(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| left.same_as(right))
            }
            (Self::Object(left), JsonKey::Object(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|((left_name, left), (right_name, right))| {
                            left_name == right_name && left.same_as(right)
                        })
            }
            _ => false,
        }
    }
}

/// The members of an object instance in ascending order of their decoded names.
pub(crate) type SortedMembers<'v> = Rc<[(&'v SmolStr, &'v Value)]>;

/// What one validation call learns about its instance nodes, cached by node address: the
/// equality key of a node and the sorted members of an object.
///
/// The caller keeps every instance node alive and unmoved while this cache exists, so an
/// address always names the same node. The `'v` borrows make the compiler check that.
#[derive(Debug, Default)]
pub(crate) struct Instances<'v> {
    keys: HashMap<*const Value, Result<Rc<ValueKey>, NumberError>, AddrBuild>,
    members: HashMap<*const HashMap<SmolStr, Value>, SortedMembers<'v>, AddrBuild>,
}

impl<'v> Instances<'v> {
    /// The members of `map`, sorted by name once per call.
    #[inline(never)]
    pub(crate) fn members(&mut self, map: &'v HashMap<SmolStr, Value>) -> SortedMembers<'v> {
        Rc::clone(self.members.entry(ptr::from_ref(map)).or_insert_with(|| {
            let mut members: Vec<_> = map.iter().collect();
            members.sort_unstable_by(|left, right| left.0.cmp(right.0));
            members.into()
        }))
    }
    /// The key of `val`. Fails when any number in it is out of range. Each node's key is built
    /// once and then shared, so the keys of all of an input's nodes cost time linear in its size.
    pub(crate) fn key(&mut self, val: &'v Value) -> Result<Rc<ValueKey>, NumberError> {
        let at = ptr::from_ref(val);
        if let Some(key) = self.keys.get(&at) {
            return key.clone();
        }
        let key = self.build_key(val);
        self.keys.insert(at, key.clone());
        key
    }

    fn build_key(&mut self, val: &'v Value) -> Result<Rc<ValueKey>, NumberError> {
        #[cfg(test)]
        crate::validation::visits::key_node();
        Ok(Rc::new(match val {
            Value::Null => ValueKey::Null,
            Value::Bool(b) => ValueKey::Bool(*b),
            Value::Number(num) => ValueKey::Number(ExactNumber::parse(num.as_str())?),
            Value::String(s) => ValueKey::String(s.clone()),
            Value::Array(items) => ValueKey::Array(
                items
                    .iter()
                    .map(|item| self.key(item))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Map(map) => ValueKey::Object(
                self.members(map)
                    .iter()
                    .map(|(name, member)| Ok(((*name).clone(), self.key(member)?)))
                    .collect::<Result<_, _>>()?,
            ),
        }))
    }

    /// Whether two elements of `items` are equal JSON values: one key per element, sorted, then
    /// adjacent keys compared. Fails when any number in any element is out of range.
    fn has_duplicate(&mut self, items: &'v [Value]) -> Result<bool, NumberError> {
        let mut keys = Vec::with_capacity(items.len());
        for item in items {
            keys.push(self.key(item)?);
            #[cfg(test)]
            counters::key_built();
        }
        keys.sort_by(|left, right| {
            #[cfg(test)]
            counters::compared();
            left.cmp(right)
        });
        Ok(keys.windows(2).any(|pair| {
            #[cfg(test)]
            counters::compared();
            matches!(pair, [left, right] if left == right)
        }))
    }
}

/// Test-only counters for `uniqueItems`: top-level keys used and top-level key comparisons
/// (sorting and the adjacent pass), so a test can bound the work independently of the strategy.
#[cfg(test)]
pub(crate) mod counters {
    use std::cell::Cell;

    thread_local! {
        static KEYS_BUILT: Cell<u64> = const { Cell::new(0) };
        static COMPARISONS: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn key_built() {
        KEYS_BUILT.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn compared() {
        COMPARISONS.with(|c| c.set(c.get() + 1));
    }

    /// Reset both counters and return the values they held: `(keys built, comparisons)`.
    pub(crate) fn take() -> (u64, u64) {
        (
            KEYS_BUILT.with(|c| c.replace(0)),
            COMPARISONS.with(|c| c.replace(0)),
        )
    }
}

// ------------------------------------------------------------------------------------------------
// Constraints
// ------------------------------------------------------------------------------------------------

/// A numeric bound keyword, its value if present, and whether a comparison of the instance
/// against that value satisfies it.
type Bound<'a> = (&'static str, &'a Option<ExactNumber>, fn(Ordering) -> bool);

/// The value keywords of one schema node, already parsed.
#[derive(Debug, Clone, Default)]
pub(crate) struct Constraints {
    minimum: Option<ExactNumber>,
    maximum: Option<ExactNumber>,
    exclusive_minimum: Option<ExactNumber>,
    exclusive_maximum: Option<ExactNumber>,
    min_length: Option<u64>,
    max_length: Option<u64>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    unique_items: bool,
    const_value: Option<JsonKey>,
}

fn out_of_range_message(keyword: &str) -> String {
    format!(
        "Expected `{keyword}` attribute to be a number whose normalized decimal exponent fits in a 64-bit signed integer."
    )
}

fn bound_from(
    map: &LinkedHashMap<LocatedString, LocatedValue>,
    keyword: &str,
) -> Result<Option<ExactNumber>, DeserializationError> {
    let Some(json) = map.get(keyword) else {
        return Ok(None);
    };
    let Some(token) = json.get_numeric_str() else {
        if json.is_bool() && keyword.starts_with("exclusive") {
            // Draft-04 / OpenAPI 3.0 spelling (`"exclusiveMinimum": true` beside `minimum`).
            // Ignored, as before value keywords were checked.
            return Ok(None);
        }
        return Err(DeserializationError::unexpected_type(
            json,
            &format!("Expected `{keyword}` attribute to be a number."),
            ContentType::PropertyType,
        ));
    };
    ExactNumber::parse(token).map(Some).map_err(|_| {
        DeserializationError::unexpected_value(
            json,
            &out_of_range_message(keyword),
            ContentType::PropertyType,
        )
    })
}

fn count_from(
    map: &LinkedHashMap<LocatedString, LocatedValue>,
    keyword: &str,
) -> Result<Option<u64>, DeserializationError> {
    let Some(json) = map.get(keyword) else {
        return Ok(None);
    };
    let message =
        format!("Expected `{keyword}` attribute to be a non-negative integer no greater than 18446744073709551615.");
    let Some(token) = json.get_numeric_str() else {
        return Err(DeserializationError::unexpected_type(
            json,
            &message,
            ContentType::PropertyType,
        ));
    };
    ExactNumber::parse(token)
        .ok()
        .as_ref()
        .and_then(count_of_number)
        .map(Some)
        .ok_or_else(|| {
            DeserializationError::unexpected_value(json, &message, ContentType::PropertyType)
        })
}

impl Constraints {
    /// Read the value keywords of the schema object `map`, in the order they are checked. Returns
    /// `None` when the node has nothing to check. Kept out of line, like
    /// [`CheckedType::constrained_by`].
    #[inline(never)]
    pub(crate) fn from_schema(
        map: &LinkedHashMap<LocatedString, LocatedValue>,
    ) -> Result<Option<Self>, DeserializationError> {
        let minimum = bound_from(map, "minimum")?;
        let maximum = bound_from(map, "maximum")?;
        let exclusive_minimum = bound_from(map, "exclusiveMinimum")?;
        let exclusive_maximum = bound_from(map, "exclusiveMaximum")?;
        let min_length = count_from(map, "minLength")?;
        let max_length = count_from(map, "maxLength")?;
        let min_items = count_from(map, "minItems")?;
        let max_items = count_from(map, "maxItems")?;
        let unique_items = match map.get("uniqueItems") {
            None => false,
            Some(json) => json.get_bool().ok_or_else(|| {
                DeserializationError::unexpected_type(
                    json,
                    "Expected `uniqueItems` attribute to be a boolean.",
                    ContentType::PropertyType,
                )
            })?,
        };
        let const_value = map
            .get("const")
            .map(|json| {
                JsonKey::of_located(json).map_err(|_| {
                    DeserializationError::unexpected_value(
                        json,
                        "Expected every number in `const` attribute to have a normalized decimal exponent that fits in a 64-bit signed integer.",
                        ContentType::PropertyType,
                    )
                })
            })
            .transpose()?;
        let constraints = Self {
            minimum,
            maximum,
            exclusive_minimum,
            exclusive_maximum,
            min_length,
            max_length,
            min_items,
            max_items,
            unique_items,
            const_value,
        };
        Ok(if constraints.is_empty() {
            None
        } else {
            Some(constraints)
        })
    }

    fn is_empty(&self) -> bool {
        self.minimum.is_none()
            && self.maximum.is_none()
            && self.exclusive_minimum.is_none()
            && self.exclusive_maximum.is_none()
            && self.min_length.is_none()
            && self.max_length.is_none()
            && self.min_items.is_none()
            && self.max_items.is_none()
            && !self.unique_items
            && self.const_value.is_none()
    }
    /// The first keyword, in the order listed in the module documentation, that `val` violates.
    /// A keyword applies only to values of its JSON type; `const` applies to every value.
    /// Equality keys come from the call's cache.
    #[inline(never)]
    pub(crate) fn violation<'v>(
        &self,
        val: &'v Value,
        instances: &mut Instances<'v>,
    ) -> Option<&'static str> {
        match val {
            Value::Number(num) => {
                let bounds: [Bound<'_>; 4] = [
                    ("minimum", &self.minimum, |o| o != Ordering::Less),
                    ("maximum", &self.maximum, |o| o != Ordering::Greater),
                    ("exclusiveMinimum", &self.exclusive_minimum, |o| {
                        o == Ordering::Greater
                    }),
                    ("exclusiveMaximum", &self.exclusive_maximum, |o| {
                        o == Ordering::Less
                    }),
                ];
                if bounds.iter().any(|(_, bound, _)| bound.is_some()) {
                    let exact = ExactNumber::parse(num.as_str());
                    for (keyword, bound, holds) in bounds {
                        if let Some(bound) = bound {
                            match &exact {
                                Ok(exact) if holds(exact.cmp(bound)) => (),
                                _ => return Some(keyword),
                            }
                        }
                    }
                }
            }
            Value::String(s) => {
                if self.min_length.is_some() || self.max_length.is_some() {
                    let length = u64::try_from(s.chars().count()).unwrap_or(u64::MAX);
                    if self.min_length.is_some_and(|min| length < min) {
                        return Some("minLength");
                    }
                    if self.max_length.is_some_and(|max| length > max) {
                        return Some("maxLength");
                    }
                }
            }
            Value::Array(items) => {
                let length = u64::try_from(items.len()).unwrap_or(u64::MAX);
                if self.min_items.is_some_and(|min| length < min) {
                    return Some("minItems");
                }
                if self.max_items.is_some_and(|max| length > max) {
                    return Some("maxItems");
                }
                if self.unique_items && instances.has_duplicate(items).unwrap_or(true) {
                    return Some("uniqueItems");
                }
            }
            Value::Null | Value::Bool(_) | Value::Map(_) => (),
        }
        if let Some(expected) = &self.const_value {
            if !instances.key(val).is_ok_and(|key| key.same_as(expected)) {
                return Some("const");
            }
        }
        None
    }
}

// ------------------------------------------------------------------------------------------------
// Rendering an offending value
// ------------------------------------------------------------------------------------------------

/// How many Unicode scalar values of the offending value's rendering an error keeps.
pub(crate) const RENDER_LIMIT: usize = 100;

/// A compact JSON writer that stops after `remaining` scalar values.
struct Renderer {
    out: String,
    remaining: usize,
}

impl Renderer {
    /// Push one scalar; `false` once the limit is reached.
    fn push(&mut self, c: char) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.out.push(c);
        self.remaining -= 1;
        true
    }

    fn push_str(&mut self, s: &str) -> bool {
        s.chars().all(|c| self.push(c))
    }

    fn string(&mut self, s: &str) -> bool {
        if !self.push('"') {
            return false;
        }
        for c in s.chars() {
            let ok = match c {
                '"' => self.push_str("\\\""),
                '\\' => self.push_str("\\\\"),
                '\u{8}' => self.push_str("\\b"),
                '\u{c}' => self.push_str("\\f"),
                '\n' => self.push_str("\\n"),
                '\r' => self.push_str("\\r"),
                '\t' => self.push_str("\\t"),
                c if u32::from(c) < 0x20 => self.push_str(&format!("\\u{:04x}", u32::from(c))),
                c => self.push(c),
            };
            if !ok {
                return false;
            }
        }
        self.push('"')
    }

    fn value(&mut self, val: &Value) -> bool {
        match val {
            Value::Null => self.push_str("null"),
            Value::Bool(true) => self.push_str("true"),
            Value::Bool(false) => self.push_str("false"),
            Value::Number(num) => self.push_str(num.as_str()),
            Value::String(s) => self.string(s),
            Value::Array(items) => {
                if !self.push('[') {
                    return false;
                }
                for (index, item) in items.iter().enumerate() {
                    if (index > 0 && !self.push(',')) || !self.value(item) {
                        return false;
                    }
                }
                self.push(']')
            }
            Value::Map(members) => {
                if !self.push('{') {
                    return false;
                }
                let mut names: Vec<&SmolStr> = members.keys().collect();
                names.sort();
                for (index, name) in names.into_iter().enumerate() {
                    if (index > 0 && !self.push(','))
                        || !self.string(name)
                        || !self.push(':')
                        || !members.get(name).is_some_and(|member| self.value(member))
                    {
                        return false;
                    }
                }
                self.push('}')
            }
        }
    }
}

/// The first [`RENDER_LIMIT`] scalar values of `val`'s compact JSON rendering, with object members
/// sorted by decoded name and numbers in their original spelling.
pub(crate) fn render_prefix(val: &Value) -> String {
    let mut renderer = Renderer {
        out: String::new(),
        remaining: RENDER_LIMIT,
    };
    let _complete = renderer.value(val);
    renderer.out
}

/// The value keywords of one schema node, borrowed, for the general scratch route, which checks
/// them on the parsed value.
pub(crate) struct Keywords<'a> {
    pub(crate) minimum: &'a Option<ExactNumber>,
    pub(crate) maximum: &'a Option<ExactNumber>,
    pub(crate) exclusive_minimum: &'a Option<ExactNumber>,
    pub(crate) exclusive_maximum: &'a Option<ExactNumber>,
    pub(crate) min_length: Option<u64>,
    pub(crate) max_length: Option<u64>,
    pub(crate) min_items: Option<u64>,
    pub(crate) max_items: Option<u64>,
    pub(crate) unique_items: bool,
    pub(crate) const_value: &'a Option<JsonKey>,
}

impl Constraints {
    /// This node's value keywords, borrowed.
    #[inline]
    pub(crate) fn keywords(&self) -> Keywords<'_> {
        Keywords {
            minimum: &self.minimum,
            maximum: &self.maximum,
            exclusive_minimum: &self.exclusive_minimum,
            exclusive_maximum: &self.exclusive_maximum,
            min_length: self.min_length,
            max_length: self.max_length,
            min_items: self.min_items,
            max_items: self.max_items,
            unique_items: self.unique_items,
            const_value: &self.const_value,
        }
    }
}

#[cfg(test)]
mod cost_tests;
#[cfg(test)]
mod sharing_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
