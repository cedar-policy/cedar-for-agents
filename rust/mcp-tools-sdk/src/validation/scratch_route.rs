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

//! The general route of the two public scratch entries, in its own file so the ordinary walk's
//! source, and every line number its panic locations record, stay as they were.

use super::*;
use crate::data::scratch::{Pools, Session};
use crate::data::Number;
use crate::parser::json_value::LocatedString;

// ------------------------------------------------------------------------------------------------
// The general route of the two public scratch entries
// ------------------------------------------------------------------------------------------------
//
// `ServerDescription::validate_input_with` and `validate_output_with` validate the caller's parsed
// `LocatedValue` tree in place: both phases read it directly, so no owned copy of the input is
// made. The walk's memo, union and cycle tables live in the caller's scratch, in one `Workspace`,
// and keep their storage from call to call; what borrows the schema or the input stays in the call.
// A call starts and ends with every table empty: its keys are addresses that mean nothing once it
// returns.
//
// This walk is a child of the ordinary walk's module and calls the same shared helpers the
// ordinary walk's scratch instance called before, so the ordinary route compiles as it did.

/// The members of a parsed object, by decoded name.
type Members = linked_hash_map::LinkedHashMap<LocatedString, LocatedValue>;

/// A definition of the call, by address. Only compared and hashed, never turned back into a
/// reference.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
struct DefId(usize);

/// A whole parsed value node, by address.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
struct NodeId(usize);

/// A union schema node, by address.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
struct SiteId(usize);

impl DefId {
    fn of(def: &description::PropertyTypeDef) -> Self {
        Self(ptr::from_ref(def).addr())
    }
}

impl NodeId {
    fn of(node: &LocatedValue) -> Self {
        Self(ptr::from_ref(node).addr())
    }
}

impl SiteId {
    fn of(node: &PropertyType) -> Self {
        Self(ptr::from_ref(node).addr())
    }
}

/// A `$ref`'s definition and the instance node it is walked against.
type Pair = (DefId, NodeId);

/// How many new keys of one call a logged table can take back one by one.
const LOG: usize = 64;

/// A table that only gains or updates entries during a call, kept with its storage across calls.
///
/// Each new key is logged before it is added, so cleanup can remove the call's keys one by one
/// (at most [`LOG`] of them) instead of wiping the whole table. A removal can leave a tombstone,
/// which takes room from later inserts until the table is wiped or rebuilt. Cleanup therefore
/// wipes the table instead of removing keys whenever the tombstones would leave less room than
/// the most entries the table has held, so a repeat of an earlier call can neither rebuild nor
/// grow it.
struct Logged<K, V> {
    map: HashMap<K, V, AddrBuild>,
    /// The keys this call added, while there was room for them.
    keys: [K; LOG],
    logged: usize,
    /// Whether this call added more keys than the log holds.
    overflow: bool,
    /// `C`: the capacity of the table's current storage with no tombstones.
    clean: usize,
    /// `H`: the most entries the table has held at a cleanup.
    high: usize,
    /// `E`: removals that may have left a tombstone since the storage was last replaced or wiped.
    debt: usize,
    #[cfg(test)]
    stats: scratch_tests::LoggedStats,
}

impl<K: Copy + Default + Eq + std::hash::Hash, V> Logged<K, V> {
    fn new() -> Self {
        Self {
            map: HashMap::default(),
            keys: [K::default(); LOG],
            logged: 0,
            overflow: false,
            clean: 0,
            high: 0,
            debt: 0,
            #[cfg(test)]
            stats: scratch_tests::LoggedStats::default(),
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    /// Add `key`, or update it. An update reserves no room. A new key is logged before it is
    /// added, so an interruption between the two leaves only a key that is not there to remove.
    fn insert(&mut self, key: K, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        match self.keys.get_mut(self.logged) {
            Some(entry) => {
                *entry = key;
                self.logged += 1;
            }
            None => self.overflow = true,
        }
        self.map.insert(key, value);
    }

    /// Empty the table and keep its storage. Allocates nothing and cannot panic.
    fn cleanup(&mut self) {
        let capacity = self.map.capacity();
        if capacity > self.clean {
            // Only new storage raises the capacity past its value with no tombstones.
            self.clean = capacity;
            self.debt = 0;
        }
        self.high = self.high.max(self.map.len());
        if !self.map.is_empty() {
            let budget = (self.clean / 2).min(self.clean.saturating_sub(self.high));
            if self.overflow || self.debt > budget || self.logged > budget - self.debt {
                #[cfg(test)]
                self.stats.wiped(self.overflow);
                self.map.clear();
                self.debt = 0;
            } else {
                for key in self.keys.iter().take(self.logged) {
                    let before = self.map.capacity();
                    self.map.remove(key);
                    self.debt = self
                        .debt
                        .saturating_add(before.saturating_sub(self.map.capacity()));
                    #[cfg(test)]
                    self.stats.removed();
                }
                if !self.map.is_empty() {
                    // An entry escaped the log: wipe what is left.
                    #[cfg(test)]
                    self.stats.recovered();
                    self.map.clear();
                    self.debt = 0;
                }
            }
        }
        self.logged = 0;
        self.overflow = false;
    }
}

/// A remembered failure: the payload of a missing required property, which is owned, or an index
/// into the call's own failure records, which may borrow the input.
enum Slot {
    Missing(SmolStr),
    Local(usize),
}

/// The tables of the general scratch route and the recycle traversal's stack, kept in the caller's
/// scratch. Each table holds entries of one call only and is empty between calls. Its keys are
/// addresses, never references, so the scratch stays `Send`.
pub(crate) struct Workspace {
    /// The recycle traversal's stack of values still to take apart.
    pending: Vec<TypedValue>,
    /// Phase 1's result for each remembered `(definition, instance)` pair: 0 for success, or a
    /// one-based index into `slots`.
    memo: Logged<Pair, usize>,
    slots: Vec<Slot>,
    /// The first alternative phase 1 chose at each union node that remembers its choices.
    choices: Logged<SiteId, usize>,
    /// The values at such a union whose choice differs from the first.
    others: Logged<(SiteId, NodeId), usize>,
    /// The kinds of the alternatives of each union with a `$ref` alternative.
    kinds: Logged<SiteId, Option<Kinds>>,
    /// The pairs whose `$ref` walk has not returned yet.
    in_progress: HashSet<Pair, AddrBuild>,
    /// The declared parameters that have an argument, by position.
    present: Vec<usize>,
    /// The names of the members of each object being walked, one sorted segment per object.
    order: Vec<SmolStr>,
}

impl Workspace {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            memo: Logged::new(),
            slots: Vec::new(),
            choices: Logged::new(),
            others: Logged::new(),
            kinds: Logged::new(),
            in_progress: HashSet::default(),
            present: Vec::new(),
            order: Vec::new(),
        }
    }

    /// The recycle traversal's stack.
    pub(crate) fn pending(&mut self) -> &mut Vec<TypedValue> {
        &mut self.pending
    }

    /// Empty every table and keep its storage. Allocates nothing and cannot panic. The memo's
    /// indices go before the failure slots they point to.
    pub(crate) fn cleanup(&mut self) {
        self.memo.cleanup();
        self.slots.clear();
        self.choices.cleanup();
        self.others.cleanup();
        self.kinds.cleanup();
        if !self.in_progress.is_empty() {
            self.in_progress.clear();
        }
        self.present.clear();
        self.order.clear();
        self.pending.clear();
    }
}

/// The scratch's workspace, made the first time a validation reaches a tool's parameters, on
/// either route. Only that first use builds one, out of line, so no frame holds a workspace (a
/// recycle never calls this), and this small function stays out of line too, so its callers'
/// frames do not grow.
#[inline(never)]
#[expect(
    clippy::indexing_slicing,
    reason = "The vector holds the one workspace when this returns."
)]
pub(crate) fn workspace(work: &mut Vec<Workspace>) -> &mut Workspace {
    if work.is_empty() {
        make_workspace(work);
    }
    &mut work[0]
}

/// Build the scratch's one workspace, in storage reserved for exactly one.
#[cold]
#[inline(never)]
fn make_workspace(work: &mut Vec<Workspace>) {
    work.reserve_exact(1);
    work.push(Workspace::new());
}

/// The scratch entry's input validation, after its tool lookup.
pub(crate) fn validate_input_scratch(
    tool: &ToolDescription,
    input: &Input,
    caller_defs: TypeDefs,
    session: &mut Session<'_>,
) -> Result<TypedInput, ValidationError> {
    if tool.name() != input.name() {
        return Err(ValidationError::mismatched_names(
            tool.name().to_smolstr(),
            input.name().to_smolstr(),
        ));
    }
    let args = validate_parameters_scratch(
        &tool.inputs,
        &input.args,
        &tool.type_defs.type_defs,
        caller_defs,
        session,
    )?;
    Ok(TypedInput {
        name: input.name.clone(),
        args,
    })
}

/// The scratch entry's output validation, after its tool lookup.
pub(crate) fn validate_output_scratch(
    tool: &ToolDescription,
    output: &Output,
    caller_defs: TypeDefs,
    session: &mut Session<'_>,
) -> Result<TypedOutput, ValidationError> {
    let results = validate_parameters_scratch(
        &tool.outputs,
        &output.results,
        &tool.type_defs.type_defs,
        caller_defs,
        session,
    )?;
    Ok(TypedOutput { results })
}

// Inlined into each entry together with the walk's `parameters`, so that one frame, not three,
// stays below the whole recursive walk.
#[inline(always)]
fn validate_parameters_scratch(
    types: &description::Parameters,
    vals: &HashMap<SmolStr, LocatedValue>,
    tool_defs: &TypeDefs,
    mut caller_defs: TypeDefs,
    session: &mut Session<'_>,
) -> Result<HashMap<SmolStr, TypedValue>, ValidationError> {
    let type_defs = definitions_for_call(&mut caller_defs, tool_defs, &types.type_defs.type_defs);
    let (mut pools, work) = session.parts();
    // Both routes make the workspace at first use, so that a recycle keeps its traversal stack even
    // when every validation took the array fast path.
    let work = workspace(work);
    if let Some(result) = borrowed::try_array(types, vals, type_defs, &mut pools) {
        return result;
    }
    // The walk's own state is on the heap, out of line, so this frame, which stays below the whole
    // recursive walk, holds only a pointer to it.
    let mut walk = ScratchWalk::boxed(type_defs, pools, work);
    walk.parameters(types, vals).map_err(Failure::into_error)
}

/// The state of one call of the general scratch route. `'s` borrows the schema and the call's
/// definitions, `'v` the parsed values and `'w` the caller's scratch. The tables keyed by address
/// are in the workspace; what borrows the schema or the values stays here, for this call only.
struct ScratchWalk<'s, 'v, 'w> {
    pools: Pools<'w>,
    work: &'w mut Workspace,
    type_defs: &'s TypeDefs,
    /// A schema reference site and its target in this call's definitions.
    last_def: Option<(&'s SmolStr, &'s description::PropertyTypeDef)>,
    /// How many branching points enclose the current node: unions whose alternatives can walk the
    /// same value and are trying one, and parameters whose name is declared more than once.
    union_depth: usize,
    /// The remembered failures that may borrow the input, indexed by the memo's slots.
    failures: Vec<Failure<'v>>,
    /// The declared names of each object schema node, by the address of its property list.
    declared: HashMap<*const [Property], Rc<Declared<'s>>, AddrBuild>,
}

impl<'s, 'v, 'w> ScratchWalk<'s, 'v, 'w> {
    #[inline(never)]
    fn boxed(type_defs: &'s TypeDefs, pools: Pools<'w>, work: &'w mut Workspace) -> Box<Self> {
        Box::new(Self {
            pools,
            work,
            type_defs,
            last_def: None,
            union_depth: 0,
            failures: Vec::new(),
            declared: HashMap::default(),
        })
    }

    fn resolve(&mut self, name: &'s SmolStr) -> Option<&'s description::PropertyTypeDef> {
        if let Some((last, def)) = self.last_def {
            if ptr::eq(name, last) {
                return Some(def);
            }
        }
        let def = self.type_defs.get(name)?;
        self.last_def = Some((name, def));
        Some(def)
    }

    /// Whether the alternatives of the union `node` accept pairwise disjoint JSON kinds, where a
    /// `$ref` alternative takes the kind of the node its definitions lead to.
    fn disjoint(&mut self, node: &'s PropertyType, types: &'s [PropertyType]) -> bool {
        match direct_kinds(types) {
            Direct::Disjoint => true,
            Direct::Overlapping => false,
            Direct::Refs => self.ref_kinds(node, types).is_some(),
        }
    }

    /// The kind of each alternative of the union `node`, which has a `$ref` alternative, when the
    /// kinds are disjoint. It depends on the call's definitions, so it is worked out once per call
    /// and kept by node.
    #[inline(never)]
    fn ref_kinds(&mut self, node: &'s PropertyType, types: &'s [PropertyType]) -> Option<Kinds> {
        let site = SiteId::of(node);
        if let Some(kinds) = self.work.kinds.get(&site) {
            return *kinds;
        }
        let defs = self.type_defs;
        let kinds = disjoint_kinds(types, |ty| ref_kind_bit(ty, defs));
        self.work.kinds.insert(site, kinds);
        kinds
    }

    /// The declared names of the object node whose property list is `properties`, worked out once
    /// per call and shared by both phases.
    fn declared(&mut self, properties: &'s [Property]) -> Rc<Declared<'s>> {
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

    /// Validate the arguments `vals` against `types`: phase 1 for every declared parameter in
    /// declared order, then the check for unexpected arguments in name order, then phase 2.
    #[inline(always)]
    fn parameters(
        &mut self,
        types: &'s description::Parameters,
        vals: &'v HashMap<SmolStr, LocatedValue>,
    ) -> Result<HashMap<SmolStr, TypedValue>, Failure<'v>> {
        // Every declaration of a name is checked against the same argument, so below a name
        // declared more than once a `$ref` can be reached more than once, as below a union.
        let repeated = repeated_names(types);
        for (index, property) in types.properties.iter().enumerate() {
            match vals.get(property.name()) {
                Some(val) => {
                    let branching = repeated.contains(property.name());
                    if branching {
                        self.union_depth += 1;
                    }
                    let accepted = self.accepts(property.property_type(), val);
                    if branching {
                        self.union_depth -= 1;
                    }
                    accepted?;
                    self.work.present.push(index);
                }
                None if property.is_required() => {
                    return Err(Failure::MissingRequired(property.name().into()))
                }
                None => (),
            }
        }
        let present = self.work.present.len();
        // With unique declarations, each present parameter matches a distinct argument.
        if !repeated.is_empty() || present != vals.len() {
            if let Some(name) = first_unexpected(&types.properties, vals) {
                return Err(Failure::Unexpected(name));
            }
        }

        let mut props = HashMap::new();
        let mut first = true;
        for slot in 0..present {
            let property = self
                .work
                .present
                .get(slot)
                .and_then(|&index| types.properties.get(index))
                .ok_or(Failure::Type)?;
            let val = vals.get(property.name()).ok_or(Failure::Type)?;
            let ty_val = self.build(property.property_type(), val)?;
            if first {
                self.pools.prepare_root(&mut props, vals.len());
                first = false;
            }
            props.insert(property.name.clone(), ty_val);
        }
        if first {
            self.pools.prepare_root(&mut props, 0);
        }
        Ok(props)
    }

    // Phase 1: acceptance

    /// Whether `node` accepts `val`. Each composite case is a separate function with a plain
    /// loop, so one nesting level of the value uses a few small stack frames.
    fn accepts(
        &mut self,
        node: &'s PropertyType,
        val: &'v LocatedValue,
    ) -> Result<(), Failure<'v>> {
        #[cfg(test)]
        scratch_tests::reached(self.work);
        match node {
            PropertyType::Array { element_ty } => self.accepts_array(element_ty, val),
            PropertyType::Tuple { types } => self.accepts_tuple(types, val),
            PropertyType::Union { types } => self.accepts_union(node, types, val),
            PropertyType::Object {
                properties,
                additional_properties,
            } => self.accepts_object(properties, additional_properties.as_deref(), val),
            PropertyType::Ref { name } => self.accepts_ref(name, val),
            _ => accepts_located_scalar(node, val),
        }
    }

    #[inline(never)]
    fn accepts_array(
        &mut self,
        element: &'s PropertyType,
        val: &'v LocatedValue,
    ) -> Result<(), Failure<'v>> {
        let items = val.get_array().ok_or(Failure::Type)?;
        for item in items {
            self.accepts(element, item)?;
        }
        Ok(())
    }

    #[inline(never)]
    fn accepts_tuple(
        &mut self,
        types: &'s [PropertyType],
        val: &'v LocatedValue,
    ) -> Result<(), Failure<'v>> {
        let items = val.get_array().ok_or(Failure::Type)?;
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

    /// First match: the first alternative, in declared order, that accepts the value. Its index
    /// is remembered for phase 2, unless phase 2 can find it again from the value's kind or by
    /// repeating a few scalar checks.
    #[inline(never)]
    fn accepts_union(
        &mut self,
        node: &'s PropertyType,
        types: &'s [PropertyType],
        val: &'v LocatedValue,
    ) -> Result<(), Failure<'v>> {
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

    /// Leave the union `node`: undo its branching count, and remember the alternative chosen at
    /// `val`, if any, unless phase 2 can find it again.
    #[inline(never)]
    fn leave_union(
        &mut self,
        node: &'s PropertyType,
        val: &'v LocatedValue,
        chosen: Option<usize>,
    ) {
        let types = alternatives(node);
        let disjoint = self.disjoint(node, types);
        self.union_depth -= usize::from(!disjoint);
        let Some(index) = chosen else {
            return;
        };
        if !remembers_choice(disjoint, types) {
            return;
        }
        let site = SiteId::of(node);
        match self.work.choices.get(&site).copied() {
            None => self.work.choices.insert(site, index),
            Some(first) if first != index => {
                self.work.others.insert((site, NodeId::of(val)), index);
            }
            Some(_) => (),
        }
    }

    #[inline(never)]
    fn accepts_object(
        &mut self,
        properties: &'s [Property],
        additional: Option<&'s PropertyType>,
        val: &'v LocatedValue,
    ) -> Result<(), Failure<'v>> {
        let members = val.get_object().ok_or(Failure::Type)?;
        if let Some((property, member)) = sole_declared_located_member(properties, members) {
            return self.accepts(&property.prop_type, member);
        }
        let declared = self.declared(properties);
        let mut matched = 0;
        for (property, &first) in properties.iter().zip(declared.first.iter()) {
            let member = if first {
                members.get(property.name.as_str())
            } else {
                None
            };
            match member {
                Some(member) => {
                    self.accepts(&property.prop_type, member)?;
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
        self.accepts_others(&declared, additional, members)
    }

    /// The members of an object that no declared property matched, in ascending name order. Their
    /// names go into a new segment at the end of `order`, which is sorted and then read one name at
    /// a time, so nothing borrows the vector across the recursive calls. Each nested object adds
    /// its own segment, and the segment is cut again on every return.
    #[inline(never)]
    fn accepts_others(
        &mut self,
        declared: &Declared<'s>,
        additional: Option<&'s PropertyType>,
        members: &'v Members,
    ) -> Result<(), Failure<'v>> {
        let mark = self.work.order.len();
        self.work
            .order
            .extend(members.keys().map(LocatedString::to_smolstr));
        if let Some(segment) = self.work.order.get_mut(mark..) {
            segment.sort_unstable();
        }
        let mut next = mark;
        let result = loop {
            let Some(name) = self.work.order.get(next).cloned() else {
                break Ok(());
            };
            next += 1;
            if declared.names.contains(name.as_str()) {
                continue;
            }
            let Some(member) = members.get(name.as_str()) else {
                continue;
            };
            match additional {
                Some(ty) => {
                    if let Err(failure) = self.accepts(ty, member) {
                        break Err(failure);
                    }
                }
                None => break Err(Failure::Unexpected(original_name(members, &name))),
            }
        };
        self.work.order.truncate(mark);
        result
    }

    /// Resolve a `$ref` against the call's definitions, reusing the result for a `(definition,
    /// instance)` pair seen before and stopping the call when the pair is already being walked.
    #[inline(never)]
    fn accepts_ref(&mut self, name: &'s SmolStr, val: &'v LocatedValue) -> Result<(), Failure<'v>> {
        let Some(def) = self.resolve(name) else {
            return Err(Failure::TypeName(name.clone()));
        };
        if is_leaf(def.property_type()) {
            // No child schema: no cycle can pass through it and nothing below it is repeated.
            return self.accepts(def.property_type(), val);
        }
        let pair = (DefId::of(def), NodeId::of(val));
        // Below a branching point another path of this call can reach the pair, so its result is
        // remembered. Elsewhere the pair is reached once, and only the cycle guard is needed.
        let remembered = self.union_depth != 0;
        if remembered {
            if let Some(result) = self.recall(pair) {
                return result;
            }
        }
        if !self.work.in_progress.insert(pair) {
            return Err(Failure::Recursive(name.clone()));
        }
        let result = self.accepts(def.property_type(), val);
        self.work.in_progress.remove(&pair);
        if remembered && !matches!(result, Err(Failure::Recursive(_))) {
            self.remember(pair, &result);
        }
        result
    }

    /// The remembered result of `pair`, if any. A slot that is not there counts as no memory, so
    /// the pair is walked again.
    #[inline(never)]
    fn recall(&self, pair: Pair) -> Option<Result<(), Failure<'v>>> {
        let value = *self.work.memo.get(&pair)?;
        #[cfg(test)]
        scratch_tests::recalled(value);
        let Some(index) = value.checked_sub(1) else {
            return Some(Ok(()));
        };
        match self.work.slots.get(index)? {
            Slot::Missing(name) => Some(Err(Failure::MissingRequired(name.clone()))),
            Slot::Local(local) => self.failures.get(*local).cloned().map(Err),
        }
    }

    #[inline(never)]
    fn remember(&mut self, pair: Pair, result: &Result<(), Failure<'v>>) {
        let value = match result {
            Ok(()) => 0,
            Err(failure) => {
                let slot = if let Failure::MissingRequired(name) = failure {
                    Slot::Missing(name.clone())
                } else {
                    self.failures.push(failure.clone());
                    Slot::Local(self.failures.len() - 1)
                };
                self.work.slots.push(slot);
                self.work.slots.len()
            }
        };
        #[cfg(test)]
        scratch_tests::stored_memo();
        self.work.memo.insert(pair, value);
    }

    // Phase 2: typed values along the accepted path

    /// The typed value of `val`, which phase 1 accepted against `node`. At each union it takes the
    /// alternative phase 1 chose, so every `TypedValue` node is built once.
    fn build(
        &mut self,
        node: &'s PropertyType,
        val: &'v LocatedValue,
    ) -> Result<TypedValue, Failure<'v>> {
        #[cfg(test)]
        scratch_tests::building(self.work);
        match node {
            PropertyType::Array { element_ty } => self.build_array(element_ty, val),
            PropertyType::Tuple { types } => self.build_tuple(types, val),
            PropertyType::Union { types } => self.build_union(node, types, val),
            PropertyType::Object {
                properties,
                additional_properties,
            } => self.build_object(properties, additional_properties.as_deref(), val),
            PropertyType::Ref { name } => self.build_ref(name, val),
            _ => build_located_scalar(node, val),
        }
    }

    #[inline(never)]
    fn build_array(
        &mut self,
        element: &'s PropertyType,
        val: &'v LocatedValue,
    ) -> Result<TypedValue, Failure<'v>> {
        let items = val.get_array().ok_or(Failure::Type)?;
        let mut typed = self.pools.vector(items.len());
        for item in items {
            typed.push(self.build(element, item)?);
        }
        Ok(TypedValue::Array(typed))
    }

    #[inline(never)]
    fn build_tuple(
        &mut self,
        types: &'s [PropertyType],
        val: &'v LocatedValue,
    ) -> Result<TypedValue, Failure<'v>> {
        let items = val.get_array().ok_or(Failure::Type)?;
        let mut typed = self.pools.vector(items.len());
        for (item, ty) in items.iter().zip(types) {
            typed.push(self.build(ty, item)?);
        }
        Ok(TypedValue::Tuple(typed))
    }

    /// The alternative phase 1 chose at a union: remembered, or found again from the value's kind
    /// or by repeating the scalar checks.
    #[inline(never)]
    fn chosen(
        &mut self,
        node: &'s PropertyType,
        types: &'s [PropertyType],
        val: &'v LocatedValue,
    ) -> Option<usize> {
        let site = SiteId::of(node);
        if let Some(&first) = self.work.choices.get(&site) {
            let other = self.work.others.get(&(site, NodeId::of(val)));
            return Some(other.copied().unwrap_or(first));
        }
        match direct_kinds(types) {
            Direct::Disjoint => return located_kind_match(types, val, |_, ty| kind_bit(ty)),
            Direct::Refs => {
                if let Some(kinds) = self.ref_kinds(node, types) {
                    let kind =
                        |index: usize, _: &PropertyType| kinds.get(index).copied().unwrap_or(0);
                    return located_kind_match(types, val, kind);
                }
            }
            Direct::Overlapping => (),
        }
        if all_plain_scalars(types) {
            types
                .iter()
                .position(|ty| accepts_located_scalar(ty, val).is_ok())
        } else {
            None
        }
    }

    #[inline(never)]
    fn build_union(
        &mut self,
        node: &'s PropertyType,
        types: &'s [PropertyType],
        val: &'v LocatedValue,
    ) -> Result<TypedValue, Failure<'v>> {
        let index = self.chosen(node, types, val).ok_or(Failure::Union)?;
        let ty = types.get(index).ok_or(Failure::Union)?;
        let value = self.build(ty, val)?;
        Ok(TypedValue::Union {
            index,
            value: self.pools.boxed(value),
        })
    }

    #[inline(never)]
    fn build_object(
        &mut self,
        properties: &'s [Property],
        additional: Option<&'s PropertyType>,
        val: &'v LocatedValue,
    ) -> Result<TypedValue, Failure<'v>> {
        let members = val.get_object().ok_or(Failure::Type)?;
        if let Some((property, member)) = sole_declared_located_member(properties, members) {
            return self.build_singleton(property, member, additional.is_some());
        }
        self.build_object_general(properties, additional, members)
    }

    #[inline(never)]
    fn build_singleton(
        &mut self,
        property: &'s Property,
        member: &'v LocatedValue,
        has_additional_properties: bool,
    ) -> Result<TypedValue, Failure<'v>> {
        let value = self.build(&property.prop_type, member)?;
        Ok(TypedValue::Object {
            properties: self.pools.singleton(property.name.clone(), value),
            additional_properties: self.pools.map(0),
            declared_shape: DeclaredObjectShape {
                property_names: vec![property.name.clone()],
                has_additional_properties,
            },
        })
    }

    #[inline(never)]
    fn build_object_general(
        &mut self,
        properties: &'s [Property],
        additional: Option<&'s PropertyType>,
        members: &'v Members,
    ) -> Result<TypedValue, Failure<'v>> {
        let declared = self.declared(properties);
        // Each map starts with room for every entry it can get, so it never grows.
        let mut props = self.pools.map(members.len().min(properties.len()));
        for (property, &first) in properties.iter().zip(declared.first.iter()) {
            if first {
                if let Some(member) = members.get(property.name.as_str()) {
                    let value = self.build(&property.prop_type, member)?;
                    put(&mut props, &property.name, value);
                }
            }
        }
        let mut additional_props = self.pools.map(members.len().saturating_sub(props.len()));
        if props.len() < members.len() {
            for (name, member) in members {
                if declared.names.contains(name.as_str()) {
                    continue;
                }
                let ty = additional.ok_or(Failure::Unexpected(name.as_str()))?;
                let ty_val = self.build(ty, member)?;
                put_located(&mut additional_props, name, ty_val);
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
    fn build_ref(
        &mut self,
        name: &'s SmolStr,
        val: &'v LocatedValue,
    ) -> Result<TypedValue, Failure<'v>> {
        let def = self.resolve_for_build(name)?;
        let value = self.build(def.property_type(), val)?;
        Ok(self.wrap_ref(name, value))
    }

    #[inline(never)]
    fn wrap_ref(&mut self, name: &SmolStr, value: TypedValue) -> TypedValue {
        TypedValue::Ref {
            name: name.clone(),
            val: self.pools.boxed(value),
        }
    }

    #[inline(never)]
    fn resolve_for_build(
        &mut self,
        name: &'s SmolStr,
    ) -> Result<&'s description::PropertyTypeDef, Failure<'v>> {
        self.resolve(name)
            .ok_or_else(|| Failure::TypeName(name.clone()))
    }
}

/// Add a built member to its object's map, out of line, so the recursive frame that builds the
/// members holds neither the key's copy nor the value the insert replaces.
#[inline(never)]
fn put(map: &mut HashMap<SmolStr, TypedValue>, name: &SmolStr, value: TypedValue) {
    map.insert(name.clone(), value);
}

/// [`put`] for a member name as the input spells it.
#[inline(never)]
fn put_located(map: &mut HashMap<SmolStr, TypedValue>, name: &LocatedString, value: TypedValue) {
    map.insert(name.to_smolstr(), value);
}

/// The smallest argument name that no parameter declares.
#[inline(never)]
fn first_unexpected<'v>(
    properties: &[Property],
    vals: &'v HashMap<SmolStr, LocatedValue>,
) -> Option<&'v str> {
    let declared: HashSet<&str> = properties.iter().map(Property::name).collect();
    vals.keys()
        .map(SmolStr::as_str)
        .filter(|name| !declared.contains(name))
        .min()
}

/// The name of the member `name` as the input spells it, which borrows the input.
fn original_name<'v>(members: &'v Members, name: &str) -> &'v str {
    members
        .keys()
        .map(LocatedString::as_str)
        .find(|key| *key == name)
        .unwrap_or_default()
}

fn sole_declared_located_member<'s, 'v>(
    properties: &'s [Property],
    members: &'v Members,
) -> Option<(&'s Property, &'v LocatedValue)> {
    let [property] = properties else {
        return None;
    };
    if members.len() != 1 {
        return None;
    }
    let (name, member) = members.iter().next()?;
    (name.as_str() == property.name.as_str()).then_some((property, member))
}

/// The JSON kind of a parsed value, as the bit of [`kind_bit`].
fn located_value_bit(val: &LocatedValue) -> u8 {
    if val.is_null() {
        1
    } else if val.is_bool() {
        2
    } else if val.is_number() {
        4
    } else if val.is_string() {
        8
    } else if val.is_array() {
        16
    } else {
        32
    }
}

/// The alternative of `val`'s kind, in a union whose alternatives' kinds, by index and node, are
/// given by `kind` and are disjoint.
fn located_kind_match(
    types: &[PropertyType],
    val: &LocatedValue,
    kind: impl Fn(usize, &PropertyType) -> u8,
) -> Option<usize> {
    let bit = located_value_bit(val);
    types
        .iter()
        .enumerate()
        .position(|(index, ty)| kind(index, ty) == bit)
}

/// Phase 1 for the cases with no child schema. The plain kinds are tested on the parsed value.
/// The string formats and enums use the ordinary route's rules, on an owned copy of the string
/// that shares its text, and the failure is then pointed back at the input's text.
fn accepts_located_scalar<'v>(ty: &PropertyType, val: &'v LocatedValue) -> Result<(), Failure<'v>> {
    match ty {
        PropertyType::Unknown => Ok(()),
        PropertyType::Bool if val.is_bool() => Ok(()),
        PropertyType::Number if val.is_number() => Ok(()),
        PropertyType::String if val.is_string() => Ok(()),
        PropertyType::Null if val.is_null() => Ok(()),
        PropertyType::Integer => {
            let lexeme = val.get_numeric_str().ok_or(Failure::Type)?;
            match lexeme.parse::<i64>() {
                Ok(_) => Ok(()),
                Err(_) => Err(Failure::Integer(lexeme)),
            }
        }
        PropertyType::Float => {
            let lexeme = val.get_numeric_str().ok_or(Failure::Type)?;
            if lexeme.parse::<f64>().is_ok_and(f64::is_finite) {
                Ok(())
            } else {
                Err(Failure::Float(lexeme))
            }
        }
        PropertyType::Decimal
        | PropertyType::Datetime
        | PropertyType::Duration
        | PropertyType::IpAddr
        | PropertyType::Enum { .. } => {
            let (Some(decoded), Some(text)) = (val.get_decoded(), val.get_str()) else {
                return Err(Failure::Type);
            };
            let copy = Value::String(decoded.clone());
            accepts_scalar(ty, &copy).map_err(|failure| match failure {
                Failure::Decimal(_) => Failure::Decimal(text),
                Failure::Datetime(_) => Failure::Datetime(text),
                Failure::Duration(_) => Failure::Duration(text),
                Failure::IpAddr(_) => Failure::IpAddr(text),
                Failure::EnumVariant(_) => Failure::EnumVariant(text),
                _ => Failure::Type,
            })
        }
        _ => Err(Failure::Type),
    }
}

#[inline(never)]
fn build_located_scalar<'v>(
    ty: &PropertyType,
    val: &'v LocatedValue,
) -> Result<TypedValue, Failure<'v>> {
    located_scalar_value(ty, val).ok_or(Failure::Type)
}

/// Phase 2 for the cases with no child schema: the typed value of a scalar phase 1 accepted, or
/// `None` where it would have refused the type. Strings share the input's decoded text.
fn located_scalar_value(ty: &PropertyType, val: &LocatedValue) -> Option<TypedValue> {
    Some(match ty {
        PropertyType::Unknown => TypedValue::Unknown(Value::from(val)),
        PropertyType::Bool => TypedValue::Bool(val.get_bool()?),
        PropertyType::Integer => TypedValue::Integer(val.get_numeric_str()?.parse().ok()?),
        PropertyType::Float => TypedValue::Float(
            val.get_numeric_str()?
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())?,
        ),
        PropertyType::Number => TypedValue::Number(Number::from_lexeme(val.get_numeric_str()?)),
        PropertyType::String => TypedValue::String(val.get_decoded()?.clone()),
        PropertyType::Decimal => TypedValue::Decimal(val.get_decoded()?.clone()),
        PropertyType::Datetime => TypedValue::Datetime(val.get_decoded()?.clone()),
        PropertyType::Duration => TypedValue::Duration(val.get_decoded()?.clone()),
        PropertyType::IpAddr => TypedValue::IpAddr(val.get_decoded()?.clone()),
        PropertyType::Null if val.is_null() => TypedValue::Null,
        PropertyType::Enum { .. } => TypedValue::Enum(val.get_decoded()?.clone()),
        _ => return None,
    })
}

#[cfg(test)]
#[path = "scratch_tests.rs"]
pub(crate) mod scratch_tests;
