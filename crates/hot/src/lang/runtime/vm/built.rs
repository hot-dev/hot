//! Collections of declared types that a constructor stores as they are.
//!
//! A record's constructor builds every item of a `Vec<T>` or `Map<K, V>`
//! field at the type the field declares. An item tagged with that type is
//! given back as it is, so a collection of nothing else is too: that is read
//! from the items' tags, once for a collection that is constructed with again
//! and again (an agent's messages, in the state each step rebuilds).

use super::VirtualMachine;
use crate::val::{ShapeIdentity, Val, ValIndexMap, hot_tag, names_variant, str_entry};

/// Collections found to be stored as they are, each with what it was held
/// against: a field's type info, or its `$checks` entry. Both tests read
/// nothing but the two, so an answer doesn't depend on the program or on the
/// type the field belongs to. The identity is a weak one: it keeps the
/// address from being reused, doesn't keep the items, and is lost with the
/// first write to the collection (see `ShapeIdentity`).
#[derive(Default)]
pub(super) struct BuiltCache {
    entries: Vec<(ShapeIdentity, Val)>,
    next: usize,
}

const BUILT_CACHE_SIZE: usize = 8;
/// Reading a shorter collection costs no more than keeping it here.
const BUILT_CACHE_MIN_ITEMS: usize = 32;

impl BuiltCache {
    /// `test(value, against)`, remembered when it holds for a collection.
    pub(super) fn holds(
        &mut self,
        value: &Val,
        against: &Val,
        test: fn(&Val, &Val) -> bool,
    ) -> bool {
        #[cfg(test)]
        if test_stats::BUILD_ALL.get() {
            return test(value, against);
        }
        let items = match value {
            Val::Vec(items) => items.len(),
            Val::Map(entries) => entries.len(),
            _ => 0,
        };
        if items < BUILT_CACHE_MIN_ITEMS {
            return test(value, against);
        }
        if self
            .entries
            .iter()
            .any(|(identity, known)| identity.matches(value) && same_description(known, against))
        {
            return true;
        }
        if !test(value, against) {
            return false;
        }
        if let Some(identity) = ShapeIdentity::of(value) {
            let entry = (identity, against.clone());
            if let Some(gone) = self.entries.iter_mut().find(|(known, _)| known.is_gone()) {
                *gone = entry;
            } else if self.entries.len() < BUILT_CACHE_SIZE {
                self.entries.push(entry);
            } else {
                self.entries[self.next] = entry;
                self.next = (self.next + 1) % BUILT_CACHE_SIZE;
            }
        }
        true
    }
}

/// Whether two type infos or checks say the same: most often they are one
/// constant of the program.
fn same_description(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Map(a), Val::Map(b)) if std::sync::Arc::ptr_eq(a, b) => true,
        (Val::Vec(a), Val::Vec(b)) if std::sync::Arc::ptr_eq(a, b) => true,
        _ => a == b,
    }
}

/// Whether a field declared as `type_info` holds `value` as it is: a value of
/// the type itself. An `Ok` is read as its value there.
pub(super) fn is_built(value: &Val, type_info: &Val) -> bool {
    BuiltTags::of(type_info).is_some_and(|mut tags| tags.take(value)) && !value.is_ok()
}

/// Whether `construct_typed_recursive` gives `value` back as it is at
/// `type_info`, that of a `Vec<T>` or `Map<K, V>`, as each of its items is
/// already what building it would give. `false` leaves the answer to the
/// construction. A `$check` of the collection itself is the caller's.
pub(super) fn contents_are_built(value: &Val, type_info: &Val) -> bool {
    #[cfg(test)]
    if test_stats::BUILD_ALL.get() {
        return false;
    }
    let Val::Map(info) = type_info else {
        return false;
    };
    let is = |name: &str| matches!(str_entry(info, "$type"), Some(Val::Str(t)) if &**t == name);
    if str_entry(info, "$union").is_some() {
        return false;
    }
    match value {
        Val::Vec(items) if is("Vec") => {
            str_entry(info, "$item_type").is_some_and(|info| all_built(items.iter(), info))
        }
        Val::Map(entries) if is("Map") && crate::val::tagged_type_name(entries).is_none() => {
            str_entry(info, "$value_type").is_some_and(|info| all_built(entries.values(), info))
        }
        _ => false,
    }
}

fn all_built<'v>(mut items: impl Iterator<Item = &'v Val>, type_info: &Val) -> bool {
    if let Some(mut tags) = BuiltTags::of(type_info) {
        return items.all(|item| tags.take(item));
    }
    // A collection's own `$check` would have to run on each.
    !has_check(type_info) && items.all(|item| contents_are_built(item, type_info))
}

/// Whether a value built at `type_info` takes a check of its own first.
pub(super) fn has_check(type_info: &Val) -> bool {
    matches!(type_info, Val::Map(info) if str_entry(info, "$check").is_some())
}

/// The values that building at a declared type gives back as they are, or at
/// a union with declared members, or at a built-in type (`Vec<Str?>`).
pub(super) struct BuiltTags<'t, 'v> {
    /// The type infos of the types whose tags are taken.
    types: &'t [Val],
    /// A built-in type, whose values aren't built.
    builtin: bool,
    /// Whether null is given back too.
    nullable: bool,
    /// The `$type` entry that was taken last. The tag isn't a variant's,
    /// which only a wrapper carries, so any map that starts with this entry
    /// is of the type. Values of one type mostly share both texts.
    taken: Option<(&'v str, &'v str)>,
}

impl<'t, 'v> BuiltTags<'t, 'v> {
    pub(super) fn of(type_info: &'t Val) -> Option<Self> {
        #[cfg(test)]
        if test_stats::BUILD_ALL.get() {
            return None;
        }
        let Val::Map(info) = type_info else {
            return None;
        };
        // Any key but these says more of how a value is built.
        let is_reference = info.keys().all(|key| {
            matches!(key, Val::Str(key) if matches!(
                &**key,
                "$type" | "$union" | "$optional" | "$constructed" | "$closed" | "$plain"
            ))
        });
        if !is_reference {
            return None;
        }
        let optional = matches!(str_entry(info, "$optional"), Some(Val::Bool(true)));
        Some(match str_entry(info, "$union") {
            Some(Val::Vec(members)) => Self {
                types: members,
                builtin: false,
                nullable: optional || members.iter().any(VirtualMachine::type_info_allows_null),
                taken: None,
            },
            Some(_) => return None,
            None => Self {
                types: std::slice::from_ref(type_info),
                builtin: VirtualMachine::is_builtin_type_info(type_info),
                nullable: optional,
                taken: None,
            },
        })
    }

    /// Whether `value` is given back as it is.
    #[inline]
    pub(super) fn take(&mut self, value: &'v Val) -> bool {
        #[cfg(test)]
        test_stats::READ.set(test_stats::READ.get() + 1);
        let Val::Map(map) = value else {
            return self.builtin || self.nullable && matches!(value, Val::Null);
        };
        if self.builtin {
            return !value.is_err();
        }
        if let Some((type_key, taken)) = self.taken
            && let Some((Val::Str(key), Val::Str(tag))) = map.first()
            && same_text(key, type_key)
            && same_text(tag, taken)
        {
            return true;
        }
        self.take_tagged(map)
    }

    fn take_tagged(&mut self, map: &'v ValIndexMap) -> bool {
        // An Err stops the construction, and an Ok gives its value.
        let Some(tag) = hot_tag(map).filter(|tag| !tag.starts_with("::hot::type/Result.")) else {
            return false;
        };
        let taken = self
            .types
            .iter()
            .any(|info| VirtualMachine::type_info_matches_type(info, tag));
        if taken
            && !names_variant(tag)
            && let Some((Val::Str(key), _)) = map.first()
            && &**key == "$type"
        {
            self.taken = Some((&**key, tag));
        }
        taken
    }
}

#[inline]
fn same_text(a: &str, b: &str) -> bool {
    std::ptr::eq(a, b) || a == b
}

/// For the tests that hold this module to what the construction does.
#[cfg(test)]
pub(super) mod test_stats {
    use std::cell::Cell;

    thread_local! {
        /// Build every item, as if this module knew none.
        pub(crate) static BUILD_ALL: Cell<bool> = const { Cell::new(false) };
        /// How many items had their tag read.
        pub(crate) static READ: Cell<usize> = const { Cell::new(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::compile_checked_test_vm;
    use super::test_stats::{BUILD_ALL, READ};
    use super::*;
    use crate::val;
    use std::sync::Arc;

    const TYPES: &str = r#"
::b ns

Msg type { role: Str, text: Str }

::a ns

Msg type { role: Str, text: Str }
Other type { role: Str }
Ev enum { Said(Msg), Named(Str), Left }
Op enum open { Said(Msg), Left }
Meters type Int
Small type Int where ::hot::cmp/lte(%, 10)
Nick type Msg
Sized type { size: Int }
Draft type Sized where ::hot::cmp/lte(%.size, 10)
Old type { n: Int }
Old -> Msg fn (old: Old): Msg { Msg({role: "old", text: "text"}) }
Made type { role: Str }
Made type fn (role: Str): Made { Made({role: role}) }
Msgs type Vec<Msg>
Few type Vec<Msg> where ::hot::cmp/ne(%, 0)
Batch enum { All(Vec<Msg>), By(Map<Str, Msg>), None }

R0 type { v: Vec<Msg>, n: Int }
R1 type { v: Map<Str, Msg>, n: Int }
R2 type { v: Vec<Msg?>, n: Int }
R3 type { v: Vec<Msg | Other>, n: Int }
R4 type { v: Vec<Msg>?, n: Int }
R5 type { v: Vec<Vec<Msg>>, n: Int }
R6 type { v: Map<Str, Vec<Msg>>, n: Int }
R7 type { v: Vec<Ev>, n: Int }
R8 type { v: Vec<Op>, n: Int }
R9 type { v: Vec<Nick>, n: Int }
R10 type { v: Vec<Draft>, n: Int }
R11 type { v: Vec<Meters>, n: Int }
R12 type { v: Vec<Small>, n: Int }
R13 type { v: Vec<Msg | Null>, n: Int }
R14 type { v: Vec<Msg> | Str, n: Int }
R15 type { v: Vec<Str?>, n: Int }
R16 type { v: Vec<Msg | Str>, n: Int }
R17 type { v: Map<Str, Msg | Other>, n: Int }
R18 type { v: Vec<Any?>, n: Int }
R19 type { v: Msgs, n: Int }
R20 type { v: Few, n: Int }
R21 type { v: Batch, n: Int }
R22 type { v: Vec<Made>, n: Int }
R23 type { v: Vec<Result>, n: Int }
R24 type { v: Vec<Str>, n: Int }
R25 type { v: Map<Str, Int>, n: Int }
R26 type { v: Vec<::b/Msg>, n: Int }
R27 type { v: Vec<Map<Str, Msg>?>, n: Int }
R28 type { v: Map<Str, Any?>, n: Int }
R29 type { v: Vec<Msg?> | Map<Str, Other>, n: Int }
"#;
    const RECORDS: usize = 30;

    fn tagged(tag: &str, value: Val) -> Val {
        val!({"$type": tag, "$val": value})
    }

    fn msg() -> Val {
        tagged("::a/Msg", val!({"role": "user", "text": "hi"}))
    }

    /// Items of every kind a collection could hold: what the constructors
    /// above give, data they build from, and look-alikes of both.
    fn items() -> Vec<Val> {
        let text = || val!({"role": "user", "text": "hi"});
        vec![
            msg(),
            text(),
            val!({"role": "user"}),
            val!({"role": 5, "text": "hi"}),
            // Altered since it was tagged, which its tag doesn't show.
            tagged("::a/Msg", val!({"role": 5})),
            tagged("::a/Msg", Val::Null),
            val!({"$type": "::a/Msg"}),
            val!({"$val": {"role": "user", "text": "hi"}, "$type": "::a/Msg"}),
            val!({"$type": "::a/Msg", "role": "user", "text": "hi"}),
            val!({"$type": "::a/Msg", "a": 1, "b": 2, "c": 3, "$val": 4}),
            tagged("::a/Msg.Part", text()),
            tagged("::a/Msgs", val!([msg()])),
            tagged("::a/MsgX", text()),
            tagged("::b/Msg", text()),
            tagged("a/Msg", text()),
            tagged("customer", text()),
            val!({"$type": 5, "$val": 6}),
            tagged("::a/Other", val!({"role": "user"})),
            val!({"role": "user", "extra": true}),
            tagged("::a/Old", val!({"n": 1})),
            tagged("::a/Ev.Said", msg()),
            tagged("::a/Ev.Named", val!("x")),
            val!({"$type": "::a/Ev.Left"}),
            val!({"$type": "::a/Ev.Left", "extra": 1}),
            val!({"$type": "::a/Ev.Said", "role": "user", "text": "hi"}),
            tagged("::a/Op.Said", msg()),
            val!({"$type": "::a/Op.Left"}),
            tagged("::a/Op.Later", val!(1)),
            val!({"Said": {"role": "user", "text": "hi"}}),
            val!("Left"),
            tagged("::a/Meters", val!(5)),
            tagged("::a/Small", val!(5)),
            tagged("::a/Small", val!(50)),
            tagged("::a/Nick", text()),
            tagged("::a/Sized", val!({"size": 5})),
            tagged("::a/Draft", val!({"size": 50})),
            val!({"size": 5}),
            val!({"size": 50}),
            tagged("::a/Made", val!({"role": "user"})),
            Val::err(val!("no")),
            Val::err(msg()),
            Val::ok(msg()),
            val!({"$type": "::hot::type/Result.Err", "extra": 1}),
            Val::Null,
            val!(5),
            val!(50),
            val!(5.0),
            val!(true),
            val!([]),
            val!([msg(), msg()]),
            val!([msg(), text()]),
            val!([Val::err(val!("no"))]),
            val!({}),
            val!({"k": msg()}),
            val!({"k": text(), "j": null}),
            val!({"k": Val::err(val!("no"))}),
        ]
    }

    /// Items the collection of `R<record>` holds as they are.
    fn own_items(record: usize) -> Vec<Val> {
        match record {
            2 | 13 => vec![msg(), Val::Null],
            3 | 17 => vec![msg(), tagged("::a/Other", val!({"role": "user"}))],
            5 | 6 => vec![val!([]), val!([msg(), msg()])],
            7 => vec![
                tagged("::a/Ev.Said", msg()),
                tagged("::a/Ev.Named", val!("x")),
                val!({"$type": "::a/Ev.Left"}),
            ],
            8 => vec![
                tagged("::a/Op.Said", msg()),
                val!({"$type": "::a/Op.Left"}),
                tagged("::a/Op.Later", val!(1)),
            ],
            10 => vec![tagged("::a/Sized", val!({"size": 5}))],
            11 => vec![tagged("::a/Meters", val!(5))],
            12 | 25 => vec![val!(5)],
            15 => vec![val!("x"), Val::Null],
            16 => vec![msg(), val!("x")],
            18 | 23 | 28 => vec![msg(), val!(5), Val::Null],
            22 => vec![tagged("::a/Made", val!({"role": "user"}))],
            24 => vec![val!("x")],
            26 => vec![tagged("::b/Msg", val!({"role": "user", "text": "hi"}))],
            27 => vec![val!({"k": msg()}), Val::Null],
            _ => vec![msg()],
        }
    }

    /// Deterministic, so a failure can be run again.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }

    fn collection(items: Vec<Val>, map: bool) -> Val {
        if !map {
            return Val::vec(items);
        }
        Val::map_from_iter(items.into_iter().enumerate().map(|(i, item)| {
            // A key no `Map<Str, V>` takes, now and then.
            let key = if i % 97 == 41 {
                Val::Int(i as i64)
            } else {
                Val::from(format!("k{i}"))
            };
            (key, item)
        }))
    }

    /// Constructing with and without what this module knows gives the same
    /// values, tags, errors and halts, the first time and once the
    /// collection is remembered, in both JIT modes.
    #[test]
    fn constructors_give_what_building_every_item_gives() {
        let items = items();
        for conf in [
            val!({"jit": {"mode": "off"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let mut vm = compile_checked_test_vm(TYPES, conf.clone());
            let mut construct = |name: &str, value: &Val, build_all: bool| {
                BUILD_ALL.set(build_all);
                let given = val!({"v": value.clone(), "n": 1});
                let out = vm.call_function_bypassing_unified_lookup(name, &[given]);
                BUILD_ALL.set(false);
                if out.is_err() || vm.has_failed() {
                    vm = compile_checked_test_vm(TYPES, conf.clone());
                }
                format!("{out:?}")
            };
            let mut rng = Rng(7);
            let mut built = 0;
            for round in 0..3000 {
                let record = round % RECORDS;
                let name = format!("::a/R{record}");
                let own = own_items(record);
                let length = [0, 1, 2, 5, 33, 100][rng.below(6)];
                let mut held: Vec<Val> = (0..length)
                    .map(|_| own[rng.below(own.len())].clone())
                    .collect();
                for _ in 0..rng.below(3) {
                    if length > 0 {
                        held[rng.below(length)] = items[rng.below(items.len())].clone();
                    }
                }
                let as_map = matches!(record, 1 | 6 | 17 | 25 | 28);
                let value = match rng.below(20) {
                    0 => items[rng.below(items.len())].clone(),
                    1 => collection(held, !as_map),
                    2 => tagged("::a/Msgs", collection(held, as_map)),
                    3 => tagged("::a/Batch.All", collection(held, as_map)),
                    _ => collection(held, as_map),
                };
                let expected = construct(&name, &value, true);
                let first = construct(&name, &value, false);
                assert_eq!(first, expected, "{name} of {value:?}");
                let again = construct(&name, &value, false);
                assert_eq!(again, expected, "{name} of {value:?}, again");
                built += usize::from(!expected.contains("Result.Err"));
            }
            assert!(built > 500, "only {built} constructions succeeded");
        }
    }

    fn field(record: &Val) -> &Val {
        let Val::Map(map) = record else {
            panic!("{record:?}");
        };
        let Some(Val::Map(fields)) = str_entry(map, "$val") else {
            panic!("{record:?}");
        };
        str_entry(fields, "v").expect("v")
    }

    fn same_storage(a: &Val, b: &Val) -> bool {
        match (a, b) {
            (Val::Vec(a), Val::Vec(b)) => Arc::ptr_eq(a, b),
            (Val::Map(a), Val::Map(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// A record constructed again and again with a collection that doesn't
    /// change reads its items once, and holds the collection it was given.
    #[test]
    fn an_unchanged_collection_is_read_once() {
        for (name, value) in [
            ("::a/R0", collection(vec![msg(); 1000], false)),
            ("::a/R1", {
                let entries = (0..1000).map(|i| (Val::from(format!("k{i}")), msg()));
                Val::map_from_iter(entries)
            }),
        ] {
            let mut vm = compile_checked_test_vm(TYPES, val!({"jit": {"mode": "off"}}));
            READ.set(0);
            for n in 0..50 {
                let given = val!({"v": value.clone(), "n": n});
                let record = vm
                    .call_function_bypassing_unified_lookup(name, &[given])
                    .expect("constructs");
                assert!(same_storage(field(&record), &value), "{name}");
            }
            assert_eq!(READ.get(), 1000, "{name}");
        }
    }

    /// What is known of a collection isn't taken for another, written from it
    /// or given its storage later.
    #[test]
    fn another_collection_is_read_again() {
        let mut vm = compile_checked_test_vm(TYPES, val!({"jit": {"mode": "off"}}));
        let mut construct = |value: &Val| {
            let given = val!({"v": value.clone(), "n": 1});
            vm.call_function_bypassing_unified_lookup("::a/R0", &[given])
                .expect("constructs")
        };
        for bad in [Val::Int(5), Val::err(val!("no"))] {
            let mut value = collection(vec![msg(); 100], false);
            assert!(!construct(&value).is_err());
            let Val::Vec(items) = &mut value else {
                unreachable!()
            };
            crate::val::make_mut(items)[99] = bad;
            assert!(construct(&value).is_err());
        }
        for round in 0..200 {
            let mut items = vec![msg(); 100];
            if round % 2 == 1 {
                items[50] = Val::Null;
            }
            let record = construct(&Val::vec(items));
            assert_eq!(record.is_err(), round % 2 == 1, "round {round}");
        }
    }

    const YES: fn(&Val, &Val) -> bool = |_, _| true;
    const NO: fn(&Val, &Val) -> bool = |_, _| false;

    /// Knowing a collection doesn't hold it: it is still written in place,
    /// in its variable or taken out of its holder, and then isn't known.
    #[test]
    fn a_known_collection_is_still_written_in_place() {
        let mut cache = BuiltCache::default();
        let against = val!([1, 2, 3]);
        let mut value = collection(vec![val!([1]); 100], false);
        assert!(cache.holds(&value, &against, YES));
        assert!(cache.holds(&value, &against, NO));
        let first_item = |value: &Val| match value {
            Val::Vec(items) => items.as_ptr(),
            _ => unreachable!(),
        };
        let before = first_item(&value);
        let Val::Vec(items) = &mut value else {
            unreachable!()
        };
        crate::val::make_mut(items)[0] = Val::Null;
        assert_eq!(first_item(&value), before, "written in place");
        assert!(!cache.holds(&value, &against, NO));

        assert!(cache.holds(&value, &against, YES));
        let part = super::super::take_part_of(&mut value, &Val::Int(3));
        assert_eq!(part, Some(val!([1])));
        assert_eq!(first_item(&value), before, "taken in place");
        assert!(!cache.holds(&value, &against, NO));

        assert!(cache.holds(&value, &against, YES));
        let other = value.clone();
        assert!(super::super::take_part_of(&mut value, &Val::Int(4)).is_none());
        assert!(cache.holds(&other, &against, NO));
    }

    /// The cache keeps a few collections, and gives up those that are gone
    /// before one still in use.
    #[test]
    fn the_cache_gives_up_what_is_gone_first() {
        let mut cache = BuiltCache::default();
        let against = val!([1, 2, 3]);
        let collections = |n: usize| -> Vec<Val> {
            (0..n)
                .map(|_| collection(vec![msg(); 100], false))
                .collect()
        };
        let kept = &collections(1)[0].clone();
        assert!(cache.holds(kept, &against, YES));
        for _ in 0..100 {
            assert!(cache.holds(&collections(1)[0], &against, YES));
        }
        assert!(cache.entries.len() <= 2);
        assert!(cache.holds(kept, &against, NO));
        assert!(!cache.holds(kept, &val!([1, 2, 4]), NO));
        let held = collections(100);
        for value in &held {
            assert!(cache.holds(value, &against, YES));
        }
        assert_eq!(cache.entries.len(), BUILT_CACHE_SIZE);
        assert!(cache.holds(&held[99], &against, NO));
        assert!(!cache.holds(kept, &against, NO));
    }
}
