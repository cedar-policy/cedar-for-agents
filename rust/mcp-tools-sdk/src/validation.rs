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

//! Validation of tool inputs and outputs against the validator's view of their schemas
//! ([`CheckedType`]).
//!
//! One call works in two phases over the borrowed argument values. Phase 1 decides whether every
//! argument is accepted, remembering each `$ref` result (by definition and instance node) and
//! each union's chosen alternative, so no part of the value is checked twice against the same
//! definition. Phase 2 builds the [`TypedValue`]s along the accepted path only. A failure is
//! turned into the public [`ValidationError`] at the end.

use crate::constraints::{CheckedProperty, CheckedType, Constraints, Instances};
use crate::data::scratch::{Buffers, Ordinary};
use crate::data::{DeclaredObjectShape, Input, Output, TypedInput, TypedOutput, TypedValue, Value};
use crate::description::{self, ToolDescription};
use crate::err::ValidationError;
use crate::parser::json_value::LocatedValue;
use itertools::Itertools;
use smol_str::{SmolStr, ToSmolStr};
use std::collections::{HashMap, HashSet};
use std::ptr;
use std::rc::Rc;

/// A hasher for keys made of addresses (and slice lengths). Each word is mixed into the state by
/// a 64 x 64 -> 128-bit multiply whose two halves are xored ("folded"), so every input bit
/// reaches the low bits the table uses to pick a bucket and the high bits it keeps as a tag. A
/// plain multiply would leave the low bits of an aligned address (always zero) zero in the hash.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct AddrHasher(u64);

impl std::hash::Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            for (to, from) in word.iter_mut().zip(chunk) {
                *to = *from;
            }
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "The casts take the low and the high 64 bits of the 128-bit product."
    )]
    fn write_u64(&mut self, word: u64) {
        let product = u128::from(self.0 ^ word) * 0x9e37_79b9_7f4a_7c15_u128;
        self.0 = (product as u64) ^ ((product >> 64) as u64);
    }

    #[inline]
    fn write_usize(&mut self, word: usize) {
        self.write_u64(word as u64);
    }
}

/// Builds [`AddrHasher`]s.
pub(crate) type AddrBuild = std::hash::BuildHasherDefault<AddrHasher>;

mod borrowed;

#[cfg(test)]
mod walk_tests;

pub(crate) fn validate_input(
    tool: &ToolDescription,
    input: &Input,
    type_defs: HashMap<SmolStr, description::PropertyTypeDef>,
    buffers: impl Buffers,
) -> Result<TypedInput, ValidationError> {
    if tool.name() != input.name() {
        return Err(ValidationError::mismatched_names(
            tool.name().to_smolstr(),
            input.name().to_smolstr(),
        ));
    }

    let args = validate_parameters(
        &tool.inputs,
        &input.args,
        &tool.type_defs.type_defs,
        type_defs,
        buffers,
    )?;
    Ok(TypedInput {
        name: input.name.clone(),
        args,
    })
}

pub(crate) fn validate_output(
    tool: &ToolDescription,
    output: &Output,
    type_defs: HashMap<SmolStr, description::PropertyTypeDef>,
    buffers: impl Buffers,
) -> Result<TypedOutput, ValidationError> {
    let results = validate_parameters(
        &tool.outputs,
        &output.results,
        &tool.type_defs.type_defs,
        type_defs,
        buffers,
    )?;
    Ok(TypedOutput { results })
}

/// The type definitions of one call: server or caller, then tool, then parameter scope.
type TypeDefs = HashMap<SmolStr, description::PropertyTypeDef>;

/// A single populated scope is already the complete map for this call. With
/// several scopes, parameter definitions override tool definitions, which
/// override definitions supplied by the caller.
fn definitions_for_call<'a>(
    caller: &'a mut TypeDefs,
    tool: &'a TypeDefs,
    parameters: &'a TypeDefs,
) -> &'a TypeDefs {
    if caller.is_empty() {
        if parameters.is_empty() {
            return tool;
        }
        if tool.is_empty() {
            return parameters;
        }
    }
    caller.extend(tool.clone());
    caller.extend(parameters.clone());
    caller
}

fn validate_parameters(
    types: &description::Parameters,
    vals: &HashMap<SmolStr, LocatedValue>,
    tool_defs: &TypeDefs,
    mut caller_defs: TypeDefs,
    mut buffers: impl Buffers,
) -> Result<HashMap<SmolStr, TypedValue>, ValidationError> {
    let type_defs = definitions_for_call(&mut caller_defs, tool_defs, &types.type_defs.type_defs);

    if let Some(result) = borrowed::try_array(types, vals, type_defs, &mut buffers) {
        return result;
    }

    // Every argument is converted once, before the walk starts, into this vector, which is not
    // changed or dropped until the call returns. The walk keys its maps by the addresses of these
    // values and borrows them, so the compiler checks that each address names one live node for
    // as long as the walk exists. Arguments are kept in ascending name order, so the same input
    // always gives the same result.
    #[cfg(scratch_diagnostics)]
    crate::data::scratch_diagnostics::emit(5, 1, 0, 0);
    let mut args: Vec<(&str, Value)> = vals
        .iter()
        .map(|(name, val)| {
            #[cfg(test)]
            borrowed::tests::converted();
            (name.as_str(), Value::from(val))
        })
        .collect();
    #[cfg(scratch_diagnostics)]
    crate::data::scratch_diagnostics::emit(5, 2, 0, 0);
    args.sort_unstable_by(|left, right| left.0.cmp(right.0));
    let args = args;

    // The walk's maps are built on the heap, out of line, so this frame, which stays below the
    // whole recursive walk, holds only a pointer to them.
    let mut walk = Walk::boxed(type_defs, buffers);
    walk.parameters(types, &args).map_err(Failure::into_error)
}

/// Why phase 1 refused a value: enough to build the public [`ValidationError`] that the
/// single-pass validator returned for the same input. Cheap to clone, so a `$ref` result can be
/// remembered and reused.
#[derive(Debug, Clone)]
enum Failure<'v> {
    Type,
    Integer(&'v str),
    Float(&'v str),
    Decimal(&'v str),
    Datetime(&'v str),
    Duration(&'v str),
    IpAddr(&'v str),
    EnumVariant(&'v str),
    TupleSize {
        expected: usize,
        found: usize,
    },
    Union,
    MissingRequired(SmolStr),
    Unexpected(&'v str),
    TypeName(SmolStr),
    Constraint {
        keyword: &'static str,
        value: &'v Value,
    },
    /// A `$ref` repeated for the same instance node, so the definitions refer to themselves
    /// without consuming any part of the value. It stops the whole call: no other union
    /// alternative is tried and nothing more is remembered.
    Recursive(SmolStr),
}

impl Failure<'_> {
    fn into_error(self) -> ValidationError {
        match self {
            Self::Type => ValidationError::InvalidValueForType,
            Self::Integer(literal) => ValidationError::invalid_integer_literal(literal),
            Self::Float(literal) => ValidationError::invalid_float_literal(literal),
            Self::Decimal(literal) => ValidationError::invalid_decimal_literal(literal),
            Self::Datetime(literal) => ValidationError::invalid_datetime_literal(literal),
            Self::Duration(literal) => ValidationError::invalid_duration_literal(literal),
            Self::IpAddr(literal) => ValidationError::invalid_ipaddr_literal(literal),
            Self::EnumVariant(literal) => ValidationError::invalid_enum_variant(literal),
            Self::TupleSize { expected, found } => {
                ValidationError::wrong_tuple_size(expected, found)
            }
            Self::Union => ValidationError::InvalidValueForUnionType,
            Self::MissingRequired(name) => ValidationError::missing_required_property(name),
            Self::Unexpected(name) => ValidationError::unexpected_property(name),
            Self::TypeName(name) => ValidationError::unexpected_type_name(&name),
            Self::Constraint { keyword, value } => {
                ValidationError::constraint_violated(keyword, value)
            }
            Self::Recursive(name) => ValidationError::recursive_reference(name),
        }
    }
}

/// The first choice recorded at one union and the accepted values that chose differently.
/// Phase 2 only visits accepted values, so the common choice needs no per-value entry.
struct UnionChoices {
    first: usize,
    others: HashMap<*const Value, usize, AddrBuild>,
}

/// A definition, by its entry in the call's merged definition map, and an instance node, by
/// address. Two names for clones of one definition share a checked tree but are two entries.
type DefPair = (*const description::PropertyTypeDef, *const Value);

/// The declared names of one object schema node.
#[derive(Debug)]
struct Declared<'s> {
    /// Whether each property, by position, is the first declaration of its name. A name declared
    /// twice is matched once, by its first declaration.
    first: Box<[bool]>,
    /// Every declared name.
    names: HashSet<&'s str>,
}

#[cfg(test)]
#[derive(Default, Debug, PartialEq)]
struct FastPaths {
    resolver_calls: usize,
    cache_hits: usize,
    definition_reads: usize,
    accepts_singleton: usize,
    builds_singleton: usize,
    declared_lookups: usize,
}

type DefinitionEntry<'s> = (&'s SmolStr, &'s description::PropertyTypeDef);

/// The state of one validation call. `'s` borrows the schema (parameters and the merged type
/// definitions), `'v` the argument values. Both outlive the walk, and neither changes while it
/// exists, so the addresses its maps hold stay valid and distinct.
struct Walk<'s, 'v, B = Ordinary> {
    buffers: B,
    #[cfg(test)]
    fast: FastPaths,
    #[cfg(test)]
    choice_oracle: HashMap<(*const CheckedType, *const Value), usize>,
    type_defs: &'s TypeDefs,
    #[cfg(test)]
    entry_allocations: usize,
    /// A schema reference site and its target in this walk's immutable definitions, which may be
    /// borrowed from the one scope that has definitions or merged from several.
    /// On x86-64 Linux with glibc, boxing the pair on the first successful lookup kept the walk's
    /// 248-byte allocation request in a 256-byte chunk. An inline pair needed a 272-byte chunk.
    last_def: Option<Box<DefinitionEntry<'s>>>,
    /// Phase 1's result for each `(definition, instance)` pair a `$ref` resolved.
    memo: HashMap<DefPair, Result<(), Failure<'v>>, AddrBuild>,
    /// The alternatives phase 1 chose, grouped by union schema node.
    choices: HashMap<*const CheckedType, UnionChoices, AddrBuild>,
    /// The `(definition, instance)` pairs whose `$ref` walk has not returned yet.
    in_progress: HashSet<DefPair, AddrBuild>,
    /// How many branching points enclose the current node: unions whose alternatives can walk
    /// the same value and are trying one, and parameters whose name is declared more than once.
    union_depth: usize,
    /// Equality keys and sorted object members, by instance node.
    instances: Instances<'v>,
    /// The declared names of each object schema node, by the address of its property list. Two
    /// object nodes never share a non-empty list, and every empty list has the same, empty, entry.
    declared: HashMap<*const [CheckedProperty], Rc<Declared<'s>>, AddrBuild>,
    /// The kinds of the alternatives of each union node that has a `$ref` alternative, by node
    /// address. A `$ref`'s kind depends on the call's definitions, so it is worked out once per
    /// call rather than once per visit.
    kinds: HashMap<*const CheckedType, Option<Kinds>, AddrBuild>,
}

impl<'s, 'v, B: Buffers> Walk<'s, 'v, B> {
    /// [`Walk::new`] on the heap. Kept out of line, so the walk is not built in the caller's frame
    /// first.
    #[inline(never)]
    fn boxed(type_defs: &'s TypeDefs, buffers: B) -> Box<Self> {
        Box::new(Self::new(type_defs, buffers))
    }

    fn new(type_defs: &'s TypeDefs, buffers: B) -> Self {
        Self {
            #[cfg(test)]
            fast: FastPaths::default(),
            #[cfg(test)]
            choice_oracle: HashMap::new(),
            type_defs,
            buffers,
            last_def: None,
            #[cfg(test)]
            entry_allocations: 0,
            memo: HashMap::default(),
            choices: HashMap::default(),
            in_progress: HashSet::default(),
            union_depth: 0,
            instances: Instances::default(),
            declared: HashMap::default(),
            kinds: HashMap::default(),
        }
    }

    #[cfg(test)]
    fn allocate_entry(&mut self, entry: DefinitionEntry<'s>) -> Box<DefinitionEntry<'s>> {
        self.entry_allocations += 1;
        Box::new(entry)
    }

    fn resolve(&mut self, name: &'s SmolStr) -> Option<&'s description::PropertyTypeDef> {
        #[cfg(test)]
        {
            self.fast.resolver_calls += 1;
        }
        if let Some(&(last, def)) = self.last_def.as_deref() {
            if ptr::eq(name, last) {
                #[cfg(test)]
                {
                    self.fast.cache_hits += 1;
                }
                return Some(def);
            }
        }
        #[cfg(test)]
        {
            self.fast.definition_reads += 1;
        }
        let def = self.type_defs.get(name)?;
        match self.last_def.as_deref_mut() {
            Some(entry) => *entry = (name, def),
            None => {
                #[cfg(test)]
                let entry = self.allocate_entry((name, def));
                #[cfg(not(test))]
                let entry = Box::new((name, def));
                self.last_def = Some(entry);
            }
        }
        Some(def)
    }

    /// Whether the alternatives of the union `node` accept pairwise disjoint JSON kinds (see
    /// [`Direct`]), where a `$ref` alternative takes the kind of the node its definitions
    /// lead to. Only a union that [`direct_kinds`] cannot decide from its own alternatives needs the
    /// call's definitions ([`Walk::ref_kinds`]).
    fn disjoint(&mut self, node: &'s CheckedType, types: &'s [CheckedType]) -> bool {
        match direct_kinds(types) {
            Direct::Disjoint => true,
            Direct::Overlapping => false,
            Direct::Refs => self.ref_kinds(node, types).is_some(),
        }
    }

    /// The kind of each alternative of the union `node`, which has a `$ref` alternative (with or without value keywords), when each
    /// alternative accepts one JSON kind and no two accept the same one (see [`disjoint_kinds`]),
    /// with each `$ref` taking the kind of the node its definitions lead to. The answer depends
    /// on the call's definitions, so it is worked out once per call and kept by node address.
    #[inline(never)]
    fn ref_kinds(&mut self, node: &'s CheckedType, types: &'s [CheckedType]) -> Option<Kinds> {
        let defs = self.type_defs;
        *self
            .kinds
            .entry(ptr::from_ref(node))
            .or_insert_with(|| disjoint_kinds(types, |ty| ref_kind_bit(ty, defs)))
    }

    /// The declared names of the object node whose property list is `properties`, worked out
    /// once per call and shared by both phases.
    fn declared(&mut self, properties: &'s [CheckedProperty]) -> Rc<Declared<'s>> {
        #[cfg(test)]
        {
            self.fast.declared_lookups += 1;
        }
        let entry = self.declared.entry(ptr::from_ref(properties));
        Rc::clone(entry.or_insert_with(|| {
            let mut names = HashSet::with_capacity(properties.len());
            let first = properties
                .iter()
                .map(|property| names.insert(property.name.as_str()))
                .collect();
            Rc::new(Declared { first, names })
        }))
    }

    /// Validate the sorted arguments `args` against `types`: phase 1 for every declared
    /// parameter in declared order, then the check for unexpected arguments in name order, then
    /// phase 2.
    fn parameters(
        &mut self,
        types: &'s description::Parameters,
        args: &'v [(&'v str, Value)],
    ) -> Result<HashMap<SmolStr, TypedValue>, Failure<'v>> {
        #[cfg(test)]
        visits::start_phase(1);
        // Every declaration of a name is checked against the same argument, so below a name
        // declared more than once a `$ref` can be reached more than once, as below a union.
        let repeated = repeated_names(types);
        let mut present = Vec::new();
        for property in types.properties() {
            let found = args
                .binary_search_by(|(name, _)| (*name).cmp(property.name()))
                .ok()
                .and_then(|index| args.get(index));
            match found {
                Some((_, val)) => {
                    let branching = repeated.contains(property.name());
                    if branching {
                        self.union_depth += 1;
                    }
                    let accepted = self.accepts(&property.checked, val);
                    if branching {
                        self.union_depth -= 1;
                    }
                    accepted?;
                    present.push((property, val));
                }
                None if property.is_required() => {
                    return Err(Failure::MissingRequired(property.name().into()))
                }
                None => (),
            }
        }
        // With unique declarations, each present entry matches a distinct supplied key.
        if !repeated.is_empty() || present.len() != args.len() {
            let validated: HashSet<&str> = present
                .iter()
                .map(|(property, _)| property.name())
                .collect();
            for (name, _) in args {
                if !validated.contains(name) {
                    return Err(Failure::Unexpected(name));
                }
            }
        }

        #[cfg(test)]
        visits::start_phase(2);
        let mut props = HashMap::new();
        let mut first = true;
        for (property, val) in present {
            #[cfg(test)]
            if first {
                table_order::before_build(props.capacity());
            }
            let ty_val = self.build(&property.checked, val)?;
            if first {
                self.buffers.prepare_root(&mut props, args.len());
                first = false;
                #[cfg(test)]
                table_order::before_insert(props.capacity());
            }
            props.insert(property.name.clone(), ty_val);
        }
        if first {
            self.buffers.prepare_root(&mut props, 0);
        }
        Ok(props)
    }

    // --------------------------------------------------------------------------------------------
    // Phase 1: acceptance
    // --------------------------------------------------------------------------------------------

    /// Whether `node` accepts `val`, with the type rules of the public `PropertyType` tree and
    /// the value keywords of `Constrained` nodes.
    ///
    /// Each composite case is a separate function with a plain loop, so one nesting level of the
    /// value uses a few small stack frames rather than one frame sized for every case.
    fn accepts(&mut self, node: &'s CheckedType, val: &'v Value) -> Result<(), Failure<'v>> {
        #[cfg(test)]
        visits::enter(node);
        match node {
            CheckedType::Constrained { inner, constraints } => {
                self.accepts_constrained(inner, constraints, val)
            }
            CheckedType::Array { element, prefix } => self.accepts_array(element, prefix, val),
            CheckedType::Tuple { types } => self.accepts_tuple(types, val),
            CheckedType::Union { types } => self.accepts_union(node, types, val),
            CheckedType::Object {
                properties,
                additional,
            } => self.accepts_object(properties, additional.as_deref(), val),
            CheckedType::Ref { name } => self.accepts_ref(name, val),
            _ => accepts_scalar(node, val),
        }
    }

    #[inline(never)]
    fn accepts_constrained(
        &mut self,
        inner: &'s CheckedType,
        constraints: &'s Constraints,
        val: &'v Value,
    ) -> Result<(), Failure<'v>> {
        // An error inside `inner` is reported before this node's own keywords.
        self.accepts(inner, val)?;
        match constraints.violation(val, &mut self.instances) {
            Some(keyword) => Err(Failure::Constraint {
                keyword,
                value: val,
            }),
            None => Ok(()),
        }
    }

    #[inline(never)]
    fn accepts_array(
        &mut self,
        element: &'s CheckedType,
        prefix: &'s [CheckedType],
        val: &'v Value,
    ) -> Result<(), Failure<'v>> {
        let Value::Array(items) = val else {
            return Err(Failure::Type);
        };
        for (index, item) in items.iter().enumerate() {
            self.accepts(prefix.get(index).unwrap_or(element), item)?;
        }
        Ok(())
    }

    #[inline(never)]
    fn accepts_tuple(
        &mut self,
        types: &'s [CheckedType],
        val: &'v Value,
    ) -> Result<(), Failure<'v>> {
        let Value::Array(items) = val else {
            return Err(Failure::Type);
        };
        if types.len() != items.len() {
            return Err(Failure::TupleSize {
                expected: types.len(),
                found: items.len(),
            });
        }
        for (item, ty) in items.iter().zip(types) {
            self.accepts(ty, item)?;
        }
        Ok(())
    }

    /// First match: the first alternative, in declared order, that accepts the value. Its
    /// index is remembered for phase 2, unless phase 2 can find it again from the value's kind
    /// or by repeating a few scalar checks.
    #[inline(never)]
    fn accepts_union(
        &mut self,
        node: &'s CheckedType,
        types: &'s [CheckedType],
        val: &'v Value,
    ) -> Result<(), Failure<'v>> {
        // A union whose alternatives can walk the same value is a branching point. On the way
        // out, that and the choice to remember are worked out again from the union node rather
        // than kept, and the result stays where the call put it until it is returned, so the
        // frame on the recursive path holds no more than before.
        self.union_depth += usize::from(!self.disjoint(node, types));
        for (index, ty) in types.iter().enumerate() {
            let result = self.accepts(ty, val);
            // A repeated `$ref` stops the call: no later alternative is tried.
            if result.is_ok() || matches!(result, Err(Failure::Recursive(_))) {
                self.leave_union(node, val, result.is_ok().then_some(index));
                return result;
            }
        }
        self.leave_union(node, val, None);
        Err(Failure::Union)
    }

    /// Leave the union `node`: undo its branching count, and remember the alternative phase 1
    /// chose at `val`, if any, unless phase 2 can find it again. Kept out of line, so the union's
    /// frame on the recursive path stays small.
    #[inline(never)]
    fn leave_union(&mut self, node: &'s CheckedType, val: &'v Value, chosen: Option<usize>) {
        let types = alternatives(node);
        let disjoint = self.disjoint(node, types);
        self.union_depth -= usize::from(!disjoint);
        if let Some(index) = chosen {
            if remembers_choice(disjoint, types) {
                #[cfg(test)]
                self.choice_oracle
                    .insert((ptr::from_ref(node), ptr::from_ref(val)), index);
                let choices = self.choices.entry(ptr::from_ref(node)).or_insert_with(|| {
                    #[cfg(test)]
                    visits::stored_choice();
                    UnionChoices {
                        first: index,
                        others: HashMap::default(),
                    }
                });
                if index != choices.first {
                    #[cfg(test)]
                    visits::stored_choice();
                    choices.others.insert(ptr::from_ref(val), index);
                }
            }
        }
    }

    #[inline(never)]
    fn accepts_object(
        &mut self,
        properties: &'s [CheckedProperty],
        additional: Option<&'s CheckedType>,
        val: &'v Value,
    ) -> Result<(), Failure<'v>> {
        let Value::Map(members) = val else {
            return Err(Failure::Type);
        };
        if let Some((property, member)) = sole_declared_member(properties, members) {
            #[cfg(test)]
            {
                self.fast.accepts_singleton += 1;
            }
            return self.accepts(&property.ty, member);
        }
        let declared = self.declared(properties);
        let mut matched = 0;
        for (property, &first) in properties.iter().zip(declared.first.iter()) {
            let member = if first {
                members.get(&property.name)
            } else {
                None
            };
            match member {
                Some(member) => {
                    self.accepts(&property.ty, member)?;
                    matched += 1;
                }
                None if property.required => {
                    return Err(Failure::MissingRequired(property.name.clone()))
                }
                None => (),
            }
        }
        if matched == members.len() {
            return Ok(());
        }
        // The other members, in ascending name order.
        for &(name, member) in self.instances.members(members).iter() {
            if declared.names.contains(name.as_str()) {
                continue;
            }
            match additional {
                Some(ty) => self.accepts(ty, member)?,
                None => return Err(Failure::Unexpected(name.as_str())),
            }
        }
        Ok(())
    }

    /// Resolve a `$ref` against the call's merged definitions, reusing the result for a
    /// `(definition, instance)` pair seen before and stopping the call when the pair is already
    /// being walked.
    #[inline(never)]
    fn accepts_ref(&mut self, name: &'s SmolStr, val: &'v Value) -> Result<(), Failure<'v>> {
        let Some(def) = self.resolve(name) else {
            return Err(Failure::TypeName(name.clone()));
        };
        if is_leaf(&def.checked) {
            // No child schema: no cycle can pass through it and nothing below it is repeated.
            return self.accepts(&def.checked, val);
        }
        let pair = (ptr::from_ref(def), ptr::from_ref(val));
        // Below a branching point another path of this call can reach the pair, so its result is
        // remembered. Elsewhere the pair is reached once, and only the cycle guard is needed.
        let remembered = self.union_depth != 0;
        if remembered {
            if let Some(result) = self.memo.get(&pair) {
                #[cfg(test)]
                visits::memo_hit();
                return result.clone();
            }
        }
        if !self.in_progress.insert(pair) {
            return Err(Failure::Recursive(name.clone()));
        }
        let result = self.accepts(&def.checked, val);
        self.in_progress.remove(&pair);
        if remembered && !matches!(result, Err(Failure::Recursive(_))) {
            #[cfg(test)]
            visits::stored_memo();
            self.memo.insert(pair, result.clone());
        }
        result
    }

    // --------------------------------------------------------------------------------------------
    // Phase 2: typed values along the accepted path
    // --------------------------------------------------------------------------------------------

    /// The typed value of `val`, which phase 1 accepted against `node`. At each union it takes
    /// the alternative phase 1 chose, so every `TypedValue` node is built once.
    fn build(
        &mut self,
        mut node: &'s CheckedType,
        val: &'v Value,
    ) -> Result<TypedValue, Failure<'v>> {
        // Phase one already checked every keyword. Unwrap constraints in place so this
        // phase's dispatcher can tail-call the selected constructor at any nesting depth.
        while let CheckedType::Constrained { inner, .. } = node {
            #[cfg(test)]
            visits::enter(node);
            node = inner;
        }
        #[cfg(test)]
        visits::enter(node);
        match node {
            CheckedType::Array { element, prefix } => self.build_array(element, prefix, val),
            CheckedType::Tuple { types } => self.build_tuple(types, val),
            CheckedType::Union { types } => self.build_union(node, types, val),
            CheckedType::Object { .. } => self.build_object(node, val),
            CheckedType::Ref { name } => self.build_ref(name, val),
            _ => build_scalar_value(node, val),
        }
    }

    #[inline(never)]
    fn build_array(
        &mut self,
        element: &'s CheckedType,
        prefix: &'s [CheckedType],
        val: &'v Value,
    ) -> Result<TypedValue, Failure<'v>> {
        let Value::Array(items) = val else {
            return Err(Failure::Type);
        };
        let mut typed = self.buffers.vector(items.len());
        for (index, item) in items.iter().enumerate() {
            typed.push(self.build(prefix.get(index).unwrap_or(element), item)?);
        }
        Ok(TypedValue::Array(typed))
    }

    #[inline(never)]
    fn build_tuple(
        &mut self,
        types: &'s [CheckedType],
        val: &'v Value,
    ) -> Result<TypedValue, Failure<'v>> {
        let Value::Array(items) = val else {
            return Err(Failure::Type);
        };
        let mut typed = self.buffers.vector(items.len());
        for (item, ty) in items.iter().zip(types) {
            typed.push(self.build(ty, item)?);
        }
        Ok(TypedValue::Tuple(typed))
    }

    /// The alternative phase 1 chose at a union: remembered, or found again from the value's kind
    /// or by repeating the scalar checks. Kept out of line, so the union's frame stays small.
    #[inline(never)]
    fn chosen(
        &mut self,
        node: &'s CheckedType,
        types: &'s [CheckedType],
        val: &'v Value,
    ) -> Option<usize> {
        if let Some(choices) = self.choices.get(&ptr::from_ref(node)) {
            let choice = choices
                .others
                .get(&ptr::from_ref(val))
                .copied()
                .unwrap_or(choices.first);
            #[cfg(test)]
            assert_eq!(
                Some(&choice),
                self.choice_oracle
                    .get(&(ptr::from_ref(node), ptr::from_ref(val)))
            );
            return Some(choice);
        }
        #[cfg(test)]
        assert!(!self
            .choice_oracle
            .contains_key(&(ptr::from_ref(node), ptr::from_ref(val))));
        match direct_kinds(types) {
            Direct::Disjoint => return kind_match(types, val, |_, ty| kind_bit(ty)).ok(),
            Direct::Refs => {
                if let Some(kinds) = self.ref_kinds(node, types) {
                    let kind =
                        |index: usize, _: &CheckedType| kinds.get(index).copied().unwrap_or(0);
                    return kind_match(types, val, kind).ok();
                }
            }
            Direct::Overlapping => (),
        }
        if all_plain_scalars(types) {
            first_scalar_match(types, val).ok()
        } else {
            None
        }
    }

    #[inline(never)]
    fn build_union(
        &mut self,
        node: &'s CheckedType,
        types: &'s [CheckedType],
        val: &'v Value,
    ) -> Result<TypedValue, Failure<'v>> {
        let index = self.chosen(node, types, val).ok_or(Failure::Union)?;
        let ty = types.get(index).ok_or(Failure::Union)?;
        let value = self.build(ty, val)?;
        Ok(TypedValue::Union {
            index,
            value: self.buffers.boxed(value),
        })
    }

    #[inline(never)]
    fn build_object(
        &mut self,
        node: &'s CheckedType,
        val: &'v Value,
    ) -> Result<TypedValue, Failure<'v>> {
        let CheckedType::Object {
            properties,
            additional,
        } = node
        else {
            return Err(Failure::Type);
        };
        let additional = additional.as_deref();
        let Value::Map(members) = val else {
            return Err(Failure::Type);
        };
        if let Some((property, member)) = sole_declared_member(properties, members) {
            #[cfg(test)]
            {
                self.fast.builds_singleton += 1;
            }
            return self.build_singleton(property, member, additional.is_some());
        }
        self.build_object_general(node, members)
    }

    #[inline(never)]
    fn build_singleton(
        &mut self,
        property: &'s CheckedProperty,
        member: &'v Value,
        has_additional_properties: bool,
    ) -> Result<TypedValue, Failure<'v>> {
        let value = self.build(&property.ty, member)?;
        Ok(TypedValue::Object {
            properties: self.buffers.singleton(property.name.clone(), value),
            additional_properties: self.buffers.map(0),
            declared_shape: DeclaredObjectShape {
                property_names: vec![property.name.clone()],
                has_additional_properties,
            },
        })
    }

    #[inline(never)]
    fn build_object_general(
        &mut self,
        node: &'s CheckedType,
        members: &'v HashMap<SmolStr, Value>,
    ) -> Result<TypedValue, Failure<'v>> {
        let CheckedType::Object {
            properties,
            additional,
        } = node
        else {
            return Err(Failure::Type);
        };
        let additional = additional.as_deref();
        let declared = self.declared(properties);
        // Each map starts with room for every entry it can get, so it never grows.
        let mut props = self.buffers.map(members.len().min(properties.len()));
        for (property, &first) in properties.iter().zip(declared.first.iter()) {
            if first {
                if let Some(member) = members.get(&property.name) {
                    let value = self.build(&property.ty, member)?;
                    props.insert(property.name.clone(), value);
                }
            }
        }
        let mut additional_props = self.buffers.map(members.len().saturating_sub(props.len()));
        if props.len() < members.len() {
            for (name, member) in members {
                if declared.names.contains(name.as_str()) {
                    continue;
                }
                let ty = additional.ok_or(Failure::Unexpected(name.as_str()))?;
                let ty_val = self.build(ty, member)?;
                additional_props.insert(name.clone(), ty_val);
            }
        }
        Ok(TypedValue::Object {
            properties: props,
            additional_properties: additional_props,
            declared_shape: DeclaredObjectShape {
                property_names: properties.iter().map(|p| p.name.clone()).collect(),
                has_additional_properties: additional.is_some(),
            },
        })
    }

    #[inline(never)]
    fn build_ref(&mut self, name: &'s SmolStr, val: &'v Value) -> Result<TypedValue, Failure<'v>> {
        let def = self.resolve_for_build(name)?;
        let value = self.build(&def.checked, val)?;
        Ok(self.wrap_ref(name, value))
    }

    // Formatting a successful wrapper needs no recursive state. Keeping it out of the
    // recursive frame leaves room for the checked-tree dispatcher's additional variants.
    #[inline(never)]
    fn wrap_ref(&mut self, name: &SmolStr, value: TypedValue) -> TypedValue {
        TypedValue::Ref {
            name: name.clone(),
            val: if B::REUSES {
                self.buffers.boxed(value)
            } else {
                Box::new(value)
            },
        }
    }

    // Returning the resolution error here keeps the recursive build frame small.
    #[inline(never)]
    fn resolve_for_build(
        &mut self,
        name: &'s SmolStr,
    ) -> Result<&'s description::PropertyTypeDef, Failure<'v>> {
        self.resolve(name)
            .ok_or_else(|| Failure::TypeName(name.clone()))
    }
}

fn sole_declared_member<'s, 'v>(
    properties: &'s [CheckedProperty],
    members: &'v HashMap<SmolStr, Value>,
) -> Option<(&'s CheckedProperty, &'v Value)> {
    let [property] = properties else {
        return None;
    };
    if members.len() != 1 {
        return None;
    }
    // A sparsely occupied table can take time proportional to its capacity to iterate.
    if members.capacity() > 8 {
        return None;
    }
    let (name, member) = members.iter().next()?;
    (name == &property.name).then_some((property, member))
}

/// Whether every alternative is a plain scalar type (null, boolean, integer, float, number,
/// string, unknown), whose check is a type test or a number parse. Phase 2 repeats those checks
/// to find the alternative phase 1 chose instead of remembering it.
fn all_plain_scalars(types: &[CheckedType]) -> bool {
    types.iter().all(|ty| {
        matches!(
            ty,
            CheckedType::Unknown
                | CheckedType::Bool
                | CheckedType::Integer
                | CheckedType::Float
                | CheckedType::Number
                | CheckedType::String
                | CheckedType::Null
        )
    })
}

/// The first alternative of `types` (all plain scalars) that accepts `val`: the one phase 1 chose.
fn first_scalar_match<'v>(types: &[CheckedType], val: &'v Value) -> Result<usize, Failure<'v>> {
    for (index, ty) in types.iter().enumerate() {
        if accepts_scalar(ty, val).is_ok() {
            return Ok(index);
        }
        // A failed repeat counts as a phase 2 visit, so the bound tests see the extra checks.
        #[cfg(test)]
        visits::enter(ty);
    }
    Err(Failure::Union)
}

/// The JSON kind a schema node accepts, as one bit, or 0 when it can accept more than one kind
/// (a union, a `$ref`, unknown).
fn kind_bit(ty: &CheckedType) -> u8 {
    match ty {
        CheckedType::Null => 1,
        CheckedType::Bool => 2,
        CheckedType::Integer | CheckedType::Float | CheckedType::Number => 4,
        CheckedType::String
        | CheckedType::Decimal
        | CheckedType::Datetime
        | CheckedType::Duration
        | CheckedType::IpAddr
        | CheckedType::Enum { .. } => 8,
        CheckedType::Array { .. } | CheckedType::Tuple { .. } => 16,
        CheckedType::Object { .. } => 32,
        CheckedType::Union { .. } | CheckedType::Ref { .. } | CheckedType::Unknown => 0,
        CheckedType::Constrained { inner, .. } => kind_bit(inner),
    }
}

/// The JSON kind of a value, as the bit of [`kind_bit`].
fn value_bit(val: &Value) -> u8 {
    match val {
        Value::Null => 1,
        Value::Bool(_) => 2,
        Value::Number(_) => 4,
        Value::String(_) => 8,
        Value::Array(_) => 16,
        Value::Map(_) => 32,
    }
}

/// The name a node refers to: a `$ref`, or a `$ref` with value keywords (whose value is checked
/// against the definition first).
fn ref_name(ty: &CheckedType) -> Option<&SmolStr> {
    match ty {
        CheckedType::Ref { name } => Some(name),
        CheckedType::Constrained { inner, .. } => ref_name(inner),
        _ => None,
    }
}

/// The kind bit of a union alternative, as [`kind_bit`], except that a `$ref` (with or without
/// value keywords) takes the kind of the node its chain of definitions ends at. The chain is
/// followed for at most as many steps as the call has definitions, so a cycle stops there. A
/// missing definition, a union, unknown, or a cycle can accept any kind (0).
///
/// A `$ref` whose chain ends at a node of one kind refuses a value of another kind at that node's
/// first type test, before it walks any child or checks a value keyword, and cannot reach itself
/// again with the same value (that needs a path back with no child step, and a node of one kind
/// has none). So it divides the kinds with the other alternatives exactly as that node would.
fn ref_kind_bit(ty: &CheckedType, defs: &TypeDefs) -> u8 {
    let mut ty = ty;
    let mut steps = 0;
    while let Some(name) = ref_name(ty) {
        if steps == defs.len() {
            return 0;
        }
        steps += 1;
        #[cfg(test)]
        visits::resolve_step();
        let Some(def) = defs.get(name) else {
            return 0;
        };
        ty = &def.checked;
    }
    kind_bit(ty)
}

/// Whether a union alternative is a `$ref`, with or without value keywords.
fn is_ref(ty: &CheckedType) -> bool {
    ref_name(ty).is_some()
}

/// What a union's alternatives' kinds show before any `$ref` is followed. The kinds are disjoint
/// when each alternative accepts one JSON kind and no two accept the same one: then a value gets
/// past the first type check of one alternative at most, so phase 1's choice is the alternative
/// of the value's kind, and no two alternatives walk the same value's children.
enum Direct {
    /// Disjoint, with no `$ref` alternative.
    Disjoint,
    /// Not disjoint whatever the `$ref` alternatives lead to: two other alternatives share a kind,
    /// or one (a union, or a schema with no type) can accept any kind.
    Overlapping,
    /// Disjoint unless a `$ref` alternative shares a kind with another alternative or can accept
    /// any kind, which only the call's definitions tell.
    Refs,
}

/// [`Direct`] for `types`, in one pass over them.
fn direct_kinds(types: &[CheckedType]) -> Direct {
    let mut seen = 0;
    let mut refs = false;
    for ty in types {
        let bit = kind_bit(ty);
        if bit == 0 && is_ref(ty) {
            refs = true;
        } else if bit == 0 || seen & bit != 0 {
            return Direct::Overlapping;
        } else {
            seen |= bit;
        }
    }
    if refs {
        Direct::Refs
    } else {
        Direct::Disjoint
    }
}

/// The kind bit of each alternative of a union. There are six kinds, so a union whose
/// alternatives' kinds are disjoint has at most six alternatives.
type Kinds = [u8; 6];

/// The kind of each alternative, by `kind`, when each alternative accepts one JSON kind and no
/// two accept the same one (see [`Direct`]).
fn disjoint_kinds(types: &[CheckedType], kind: impl Fn(&CheckedType) -> u8) -> Option<Kinds> {
    let mut kinds = [0; 6];
    let mut seen = 0;
    for (index, ty) in types.iter().enumerate() {
        let bit = kind(ty);
        if bit == 0 || seen & bit != 0 {
            return None;
        }
        seen |= bit;
        // Six distinct bits fill the six slots, so a seventh alternative never gets here.
        if let Some(slot) = kinds.get_mut(index) {
            *slot = bit;
        }
    }
    Some(kinds)
}

/// The alternatives of a union node.
fn alternatives(node: &CheckedType) -> &[CheckedType] {
    match node {
        CheckedType::Union { types } => types,
        _ => &[],
    }
}

/// The alternative of `val`'s kind, in a union whose alternatives' kinds, by index and node, are
/// given by `kind` and are disjoint.
fn kind_match<'v>(
    types: &[CheckedType],
    val: &'v Value,
    kind: impl Fn(usize, &CheckedType) -> u8,
) -> Result<usize, Failure<'v>> {
    let bit = value_bit(val);
    for (index, ty) in types.iter().enumerate() {
        if kind(index, ty) == bit {
            return Ok(index);
        }
        // A failed kind test counts as a phase 2 visit, so the bound tests see it.
        #[cfg(test)]
        visits::enter(ty);
    }
    Err(Failure::Union)
}

/// Whether phase 1 remembers the alternative it chose at a union: not when phase 2 can find it
/// again with a few checks per alternative (the union's kinds are disjoint, or all its
/// alternatives are plain scalars).
fn remembers_choice(disjoint: bool, types: &[CheckedType]) -> bool {
    if disjoint {
        return false;
    }
    if all_plain_scalars(types) {
        return false;
    }
    true
}

/// The parameter names declared more than once.
fn repeated_names(types: &description::Parameters) -> HashSet<&str> {
    // A bounded scan avoids allocating a set for the common small declaration list.
    // Wider schemas retain the linear hash-based duplicate check.
    let properties = &types.properties;
    if properties.len() <= 8 {
        let mut repeated = HashSet::new();
        for (index, property) in properties.iter().enumerate() {
            if properties
                .iter()
                .take(index)
                .any(|prior| prior.name() == property.name())
            {
                repeated.insert(property.name());
            }
        }
        return repeated;
    }
    let mut seen = HashSet::new();
    let mut repeated = HashSet::new();
    for property in types.properties() {
        if !seen.insert(property.name()) {
            repeated.insert(property.name());
        }
    }
    repeated
}

/// Whether a schema node has no child schema: a scalar type, or value constraints on one (their
/// checks read only the scalar).
fn is_leaf(ty: &CheckedType) -> bool {
    let scalar = |ty: &CheckedType| {
        !matches!(
            ty,
            CheckedType::Array { .. }
                | CheckedType::Tuple { .. }
                | CheckedType::Union { .. }
                | CheckedType::Object { .. }
                | CheckedType::Ref { .. }
                | CheckedType::Constrained { .. }
        )
    };
    match ty {
        CheckedType::Constrained { inner, .. } => scalar(inner),
        _ => scalar(ty),
    }
}

/// Phase 1 for the cases with no child schema.
fn accepts_scalar<'v>(ty: &CheckedType, val: &'v Value) -> Result<(), Failure<'v>> {
    match (ty, val) {
        (CheckedType::Unknown, _)
        | (CheckedType::Bool, Value::Bool(_))
        | (CheckedType::Number, Value::Number(_))
        | (CheckedType::String, Value::String(_))
        | (CheckedType::Null, Value::Null) => Ok(()),
        (CheckedType::Integer, Value::Number(num)) => match num.to_i64() {
            Some(_) => Ok(()),
            None => Err(Failure::Integer(num.as_str())),
        },
        (CheckedType::Float, Value::Number(num)) => match num.to_f64() {
            Some(_) => Ok(()),
            None => Err(Failure::Float(num.as_str())),
        },
        (CheckedType::Decimal, Value::String(s)) => {
            if is_decimal(s) {
                Ok(())
            } else {
                Err(Failure::Decimal(s))
            }
        }
        (CheckedType::Datetime, Value::String(s)) => {
            if is_datetime(s) {
                Ok(())
            } else {
                Err(Failure::Datetime(s))
            }
        }
        (CheckedType::Duration, Value::String(s)) => {
            if is_duration(s) {
                Ok(())
            } else {
                Err(Failure::Duration(s))
            }
        }
        (CheckedType::IpAddr, Value::String(s)) => {
            if is_ipaddr(s) {
                Ok(())
            } else {
                Err(Failure::IpAddr(s))
            }
        }
        (CheckedType::Enum { variants }, Value::String(s)) => {
            if variants.contains(s) {
                Ok(())
            } else {
                Err(Failure::EnumVariant(s))
            }
        }
        _ => Err(Failure::Type),
    }
}

#[inline(never)]
fn build_scalar_value<'v>(ty: &CheckedType, val: &'v Value) -> Result<TypedValue, Failure<'v>> {
    scalar_value(ty, val).ok_or(Failure::Type)
}

/// Phase 2 for the cases with no child schema: the typed value of a scalar phase 1 accepted, or
/// `None` where it would have refused the type.
fn scalar_value(ty: &CheckedType, val: &Value) -> Option<TypedValue> {
    Some(match (ty, val) {
        (CheckedType::Unknown, val) => {
            #[cfg(scratch_diagnostics)]
            crate::data::scratch_diagnostics::emit(6, 1, 0, 0);
            let value = TypedValue::Unknown(val.clone());
            #[cfg(scratch_diagnostics)]
            crate::data::scratch_diagnostics::emit(6, 2, 0, 0);
            value
        }
        (CheckedType::Bool, Value::Bool(b)) => TypedValue::Bool(*b),
        (CheckedType::Integer, Value::Number(num)) => TypedValue::Integer(num.to_i64()?),
        (CheckedType::Float, Value::Number(num)) => TypedValue::Float(num.to_f64()?),
        (CheckedType::Number, Value::Number(num)) => TypedValue::Number(num.clone()),
        (CheckedType::String, Value::String(s)) => TypedValue::String(s.clone()),
        (CheckedType::Decimal, Value::String(s)) => TypedValue::Decimal(s.clone()),
        (CheckedType::Datetime, Value::String(s)) => TypedValue::Datetime(s.clone()),
        (CheckedType::Duration, Value::String(s)) => TypedValue::Duration(s.clone()),
        (CheckedType::IpAddr, Value::String(s)) => TypedValue::IpAddr(s.clone()),
        (CheckedType::Null, Value::Null) => TypedValue::Null,
        (CheckedType::Enum { .. }, Value::String(s)) => TypedValue::Enum(s.clone()),
        _ => return None,
    })
}

/// Test-only instrumentation of the validator: node visits counted by phase,
/// equality-key nodes built and memo hits, each with an optional bound that panics with the
/// fixture's name as soon as a count passes it, and an optional log of visited node addresses.
#[cfg(test)]
pub(crate) mod visits {
    use super::CheckedType;
    use std::cell::{Cell, RefCell};

    /// Counts for one call, or bounds on them.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Counts {
        pub(crate) phase1: u64,
        pub(crate) phase2: u64,
        pub(crate) key_nodes: u64,
        pub(crate) memo_hits: u64,
    }

    impl Counts {
        pub(crate) const ZERO: Self = Self {
            phase1: 0,
            phase2: 0,
            key_nodes: 0,
            memo_hits: 0,
        };
    }

    thread_local! {
        static COUNTS: Cell<Counts> = const { Cell::new(Counts::ZERO) };
        static PHASE: Cell<u8> = const { Cell::new(1) };
        static BOUND: RefCell<Option<(String, Counts)>> = const { RefCell::new(None) };
        static LOG: RefCell<Option<Vec<usize>>> = const { RefCell::new(None) };
    }

    fn update(change: impl FnOnce(&mut Counts)) {
        let mut counts = COUNTS.with(Cell::get);
        change(&mut counts);
        COUNTS.with(|c| c.set(counts));
        BOUND.with(|bound| {
            if let Some((name, bound)) = &*bound.borrow() {
                if counts.phase1 > bound.phase1
                    || counts.phase2 > bound.phase2
                    || counts.key_nodes > bound.key_nodes
                    || counts.memo_hits > bound.memo_hits
                {
                    panic!("{name}: counts {counts:?} passed the bound {bound:?}");
                }
            }
        });
    }

    pub(crate) fn start_phase(phase: u8) {
        PHASE.with(|p| p.set(phase));
    }

    pub(crate) fn enter(ty: &CheckedType) {
        LOG.with(|log| {
            if let Some(log) = log.borrow_mut().as_mut() {
                log.push(std::ptr::from_ref(ty) as usize);
            }
        });
        if PHASE.with(Cell::get) == 1 {
            update(|c| c.phase1 += 1);
        } else {
            update(|c| c.phase2 += 1);
        }
    }

    pub(crate) fn key_node() {
        update(|c| c.key_nodes += 1);
    }

    pub(crate) fn memo_hit() {
        update(|c| c.memo_hits += 1);
    }

    /// What a call stored or followed: union choices and `$ref` results remembered, and the
    /// `$ref` steps followed to find the kinds of union alternatives. Or bounds on them.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Stores {
        pub(crate) choices: u64,
        pub(crate) memo: u64,
        pub(crate) steps: u64,
    }

    impl Stores {
        pub(crate) const ZERO: Self = Self {
            choices: 0,
            memo: 0,
            steps: 0,
        };
    }

    thread_local! {
        static STORES: Cell<Stores> = const { Cell::new(Stores::ZERO) };
        static STORE_BOUND: RefCell<Option<(String, Stores)>> = const { RefCell::new(None) };
    }

    fn store(change: impl FnOnce(&mut Stores)) {
        let mut stores = STORES.with(Cell::get);
        change(&mut stores);
        STORES.with(|s| s.set(stores));
        STORE_BOUND.with(|bound| {
            if let Some((name, bound)) = &*bound.borrow() {
                if stores.choices > bound.choices
                    || stores.memo > bound.memo
                    || stores.steps > bound.steps
                {
                    panic!("{name}: stores {stores:?} passed the bound {bound:?}");
                }
            }
        });
    }

    pub(crate) fn stored_choice() {
        store(|s| s.choices += 1);
    }

    pub(crate) fn stored_memo() {
        store(|s| s.memo += 1);
    }

    pub(crate) fn resolve_step() {
        store(|s| s.steps += 1);
    }

    /// Reset the stores and give them bounds, named `name` in the panic message.
    pub(crate) fn bound_stores(name: &str, bound: Stores) {
        STORES.with(|s| s.set(Stores::ZERO));
        STORE_BOUND.with(|b| *b.borrow_mut() = Some((name.to_string(), bound)));
    }

    /// Return the stores since the last reset, then reset them and remove any bound.
    pub(crate) fn take_stores() -> Stores {
        STORE_BOUND.with(|b| *b.borrow_mut() = None);
        STORES.with(|s| s.replace(Stores::ZERO))
    }

    /// Reset the counts and give them bounds, named `name` in the panic message.
    pub(crate) fn bound(name: &str, bound: Counts) {
        COUNTS.with(|c| c.set(Counts::ZERO));
        BOUND.with(|b| *b.borrow_mut() = Some((name.to_string(), bound)));
    }

    /// Return the counts since the last reset, then reset them and remove any bound.
    pub(crate) fn take() -> Counts {
        BOUND.with(|b| *b.borrow_mut() = None);
        COUNTS.with(|c| c.replace(Counts::ZERO))
    }

    /// Start logging the address of every visited node.
    pub(crate) fn log() {
        LOG.with(|log| *log.borrow_mut() = Some(Vec::new()));
    }

    /// Stop logging and return the addresses logged.
    pub(crate) fn take_log() -> Vec<usize> {
        LOG.with(|log| log.borrow_mut().take().unwrap_or_default())
    }
}

fn is_decimal(str: &str) -> bool {
    let Some((integer_part, fractional_part)) = str.split('.').collect_tuple() else {
        return false;
    };

    // Validate integer part: -?0 or -?[1-9][0-9]*
    let digits = integer_part.strip_prefix('-').unwrap_or(integer_part);
    if digits.is_empty()
        || !digits.chars().all(|c| c.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return false;
    }

    // Validate fractional part: [0-9]{1,4}
    if fractional_part.is_empty()
        || fractional_part.len() > 4
        || !fractional_part.chars().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    let is_neg = integer_part.starts_with("-");

    // Construct the scaled integer value
    // Result = (integer_part * 10^4 + fractional_part * 10^(4 - fractional_part.len()))
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Casting usize between 0 and 4 will not truncate."
    )]
    let frac_scale = 10_i64.pow(4 - (fractional_part.len() as u32));
    let scale = 10_i64.pow(4);

    // Parse parts
    let Ok(int_val) = integer_part.parse::<i64>() else {
        return false;
    };

    // only ascii digits and has length 1-4 (thus parsing will not fail)
    #[expect(
        clippy::unwrap_used,
        reason = "An `i64` whose string representation has length <= 4 cannot overflow."
    )]
    let frac_val: i64 = fractional_part.parse().unwrap();
    let frac_val = frac_val * frac_scale * (if is_neg { -1 } else { 1 });

    // Check for overflow when scaling integer part
    let scaled_int = match int_val.checked_mul(scale) {
        Some(v) => v,
        None => return false,
    };

    // Check for overflow when adding fractional part
    scaled_int.checked_add(frac_val).is_some()
}

fn is_datetime(str: &str) -> bool {
    chrono::NaiveDate::parse_from_str(str, "%Y-%m-%d").is_ok()
        || chrono::DateTime::parse_from_rfc3339(str).is_ok()
        || chrono::DateTime::parse_from_str(str, "%Y-%m-%dT%H:%M:%S%z").is_ok()
        || chrono::DateTime::parse_from_str(str, "%Y-%m-%dT%H:%M:%S%.f%z").is_ok()
        || chrono::NaiveDateTime::parse_from_str(str, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
}

fn is_duration(str: &str) -> bool {
    iso8601::duration(str).is_ok()
}

fn is_ipaddr(str: &str) -> bool {
    str.parse::<std::net::IpAddr>().is_ok() || str.parse::<ipnet::IpNet>().is_ok()
}

mod scratch_route;
#[cfg(test)]
pub(crate) use scratch_route::scratch_tests;
pub(crate) use scratch_route::{
    validate_input_scratch, validate_output_scratch, workspace, Workspace,
};

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_is_decimal_positive_tests() {
        assert!(is_decimal("0.0"));
        assert!(is_decimal("922337203685477.5807"));
        assert!(is_decimal("922337203685477.580"));
        assert!(is_decimal("-922337203685477.5808"))
    }

    #[test]
    fn test_is_decimal_no_decimal_point_is_false() {
        assert!(!is_decimal("0"))
    }

    #[test]
    fn test_is_decimal_integral_potion_not_integer_is_false() {
        assert!(!is_decimal("a.0"))
    }

    #[test]
    fn test_is_decimal_fractional_portion_not_integer_is_false() {
        assert!(!is_decimal("0.a"))
    }

    #[test]
    fn test_is_decimal_fractional_portion_5_digits_is_false() {
        assert!(!is_decimal("0.00000"))
    }

    #[test]
    fn test_is_decimal_inegral_portion_overflows_is_false() {
        assert!(!is_decimal("12345678931234123412.0"))
    }

    #[test]
    fn test_is_decimal_integral_portion_scaling_overflows_is_false() {
        assert!(!is_decimal("922337203685478.0000"))
    }

    #[test]
    fn test_is_decimal_overflows_is_false() {
        assert!(!is_decimal("922337203685477.5808"));
        assert!(!is_decimal("-922337203685477.5809"))
    }

    #[test]
    fn test_is_decimal_leading_zeros_and_misplaced_minus() {
        let cases: &[(&str, bool)] = &[
            ("-01.0", false),
            ("-00.5", false),
            ("01.0", false),
            ("00.5", false),
            ("1-2.0", false),
            ("--1.0", false),
            ("-0.5", true),
            ("-1.0", true),
        ];
        for (input, expected) in cases {
            assert_eq!(is_decimal(input), *expected, "is_decimal({input:?})");
        }
    }
}

#[cfg(test)]
mod table_order {
    use crate::data::Input;
    use crate::description::ToolDescription;
    use std::cell::Cell;
    use std::collections::HashMap;

    thread_local! {
        static BUILD: Cell<Option<usize>> = const { Cell::new(None) };
        static INSERT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(super) fn before_build(capacity: usize) {
        BUILD.with(|b| b.set(Some(capacity)));
    }

    pub(super) fn before_insert(capacity: usize) {
        INSERT.with(|b| b.set(Some(capacity)));
    }

    fn take() -> (Option<usize>, Option<usize>) {
        (BUILD.with(Cell::take), INSERT.with(Cell::take))
    }

    #[test]
    fn result_table_is_empty_before_first_top_level_build() {
        let tool = ToolDescription::from_json_str(
            r#"{"name":"t","inputSchema":{"type":"object","properties":{"p":{"type":"array","items":{"anyOf":[{"type":"integer"},{"type":"string"},{"type":"boolean"}]}}},"required":["p"]}}"#,
        )
        .unwrap();
        let input =
            Input::from_json_str(r#"{"params":{"name":"t","arguments":{"p":[1,"a",true]}}}"#)
                .unwrap();
        take();
        let typed = tool.validate_input(&input, HashMap::new()).unwrap();
        assert!(typed.get_arg("p").is_some());
        let (build, _) = take();
        assert_eq!(build, Some(0), "capacity before first build, one key");

        let tool = ToolDescription::from_json_str(
            r#"{"name":"t","inputSchema":{"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"},"c":{"type":"integer"}}}}"#,
        )
        .unwrap();
        let input =
            Input::from_json_str(r#"{"params":{"name":"t","arguments":{"a":1,"b":2,"c":3}}}"#)
                .unwrap();
        take();
        tool.validate_input(&input, HashMap::new()).unwrap();
        let (build, insert) = take();
        assert_eq!(build, Some(0), "capacity before first build, three keys");
        assert_eq!(insert, Some(0), "capacity before first insert, three keys");
    }
}
