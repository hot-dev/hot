//! The order in which namespaces run their top-level bindings.
//!
//! Each namespace's bindings run as one block, namespace by namespace. A
//! binding that reads another namespace's value (`s4 ::mp::text/s4`), or
//! calls a function that does, needs that namespace to have run first.
//! Otherwise the value is missing when it is read, and the VM's fallback
//! evaluates the initializer a second time. Source order alone does not
//! guarantee this: files load alphabetically, so an importer can come first.
//!
//! [`initialization_order`] keeps source order wherever it can and moves a
//! namespace only after the namespaces whose values it reads: by name,
//! through the functions it calls, and through the types it uses, whose
//! constructors, arrows and `where` clauses run code too.
//!
//! Namespaces that read each other's values can't all have that. Those run
//! together, after what they all need. Among them, a read made by name or
//! through a call counts before one made through a type, which only might
//! run, and source order decides the rest.
//!
//! Aliases of types need no waiting: `bind_type_aliases` binds them before
//! any namespace runs.

use super::call_graph::{arrow_types, binding_reads, own_names};
use crate::lang::ast::{Namespace, NsPath, Program, Ref, Value};
use ahash::{AHashMap, AHashSet};

/// What a top-level binding is, for ordering purposes.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A function: calling it runs its body.
    Function,
    /// A type or an arrow: making, checking or converting a value runs it.
    Type,
    /// A value, computed when its namespace runs.
    Value,
    /// A qualified import (`x ::other/y`): the binding stores what it names.
    Import,
    /// The `ns` declaration: nothing to wait for.
    Other,
}

/// The top-level bindings that share a qualified name: a function's arities
/// and a type's parts can be declared separately.
struct Binding<'a> {
    kind: Kind,
    home: usize,
    values: Vec<&'a Value>,
    /// The arrows from and to a type.
    arrows: Vec<usize>,
    /// What it reads, once asked for: the binding, and whether through a type.
    reads: Option<Vec<(usize, bool)>>,
}

/// The bindings of a program, by number.
struct Bindings<'a> {
    entries: Vec<(String, &'a Namespace)>,
    own_names: Vec<AHashSet<&'a str>>,
    by_name: AHashMap<String, usize>,
    all: Vec<Binding<'a>>,
}

impl<'a> Bindings<'a> {
    fn of(entries: &[(&'a NsPath, &'a Namespace)]) -> Self {
        let mut bindings = Bindings {
            entries: entries
                .iter()
                .map(|(ns_path, namespace)| (ns_path.to_string(), *namespace))
                .collect(),
            own_names: entries.iter().map(|(_, ns)| own_names(ns)).collect(),
            by_name: AHashMap::new(),
            all: Vec::new(),
        };
        let mut arrows = Vec::new();
        for (home, (_, namespace)) in entries.iter().enumerate() {
            for (var, value) in &namespace.scope.vars {
                let kind = match value {
                    Value::Fn(_) => Kind::Function,
                    Value::TypeDef(_) | Value::TypeImplementation(_) => Kind::Type,
                    _ if var.sym.name() == "ns" => Kind::Other,
                    Value::Ref(Ref::Ns(ns_ref)) if ns_ref.function_name.is_some() => Kind::Import,
                    Value::Ref(Ref::Ns(_)) => Kind::Other,
                    _ => Kind::Value,
                };
                let ns = &bindings.entries[home].0;
                let id = *bindings
                    .by_name
                    .entry(format!("{ns}/{}", var.sym.name()))
                    .or_insert_with(|| {
                        bindings.all.push(Binding {
                            kind,
                            home,
                            values: Vec::new(),
                            arrows: Vec::new(),
                            reads: None,
                        });
                        bindings.all.len() - 1
                    });
                // A later binding of the same name is the one others see.
                bindings.all[id].kind = kind;
                bindings.all[id].values.push(value);
                for name in arrow_types(value, ns, namespace, &bindings.own_names[home]) {
                    arrows.push((name, id));
                }
            }
        }
        for (name, arrow) in arrows {
            if let Some(&id) = bindings.by_name.get(&name) {
                bindings.all[id].arrows.push(arrow);
            }
        }
        bindings
    }

    /// What binding `id` reads, or runs when it is called or made.
    fn reads(&mut self, id: usize) -> &[(usize, bool)] {
        if self.all[id].reads.is_none() {
            let home = self.all[id].home;
            let (ns, namespace) = &self.entries[home];
            let mut found: Vec<(usize, bool)> = Vec::new();
            for value in &self.all[id].values {
                binding_reads(
                    value,
                    ns,
                    namespace,
                    &self.own_names[home],
                    &mut |name, through_type| {
                        if let Some(&read) = self.by_name.get(&name) {
                            found.push((read, through_type));
                        }
                    },
                );
            }
            found.extend(self.all[id].arrows.iter().map(|&arrow| (arrow, true)));
            found.sort_unstable();
            found.dedup();
            self.all[id].reads = Some(found);
        }
        self.all[id].reads.as_deref().unwrap_or_default()
    }

    /// Whether `id`, followed through imports, is a value rather than a
    /// function or type.
    fn names_value(&mut self, id: usize) -> bool {
        let mut seen = AHashSet::new();
        let mut id = id;
        while seen.insert(id) {
            match self.all[id].kind {
                Kind::Value => return true,
                Kind::Import => match self.reads(id).first() {
                    Some(&(target, _)) => id = target,
                    None => return false,
                },
                _ => return false,
            }
        }
        false
    }

    /// The other namespaces whose values the bindings of namespace `ns` read
    /// while they run: directly, through imports, or through the functions
    /// they call and, with `through_types`, the types they use.
    fn needs(&mut self, own: &[usize], ns: usize, through_types: bool) -> AHashSet<usize> {
        let mut pending: Vec<usize> = own
            .iter()
            .copied()
            .filter(|&id| matches!(self.all[id].kind, Kind::Value | Kind::Import))
            .collect();
        let started: AHashSet<usize> = pending.iter().copied().collect();
        let mut seen: AHashSet<usize> = AHashSet::new();
        let mut needs = AHashSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let binding = &self.all[id];
            let (kind, home) = (binding.kind, binding.home);
            // An imported value is stored when the importing namespace runs.
            if home != ns && (kind == Kind::Value || kind == Kind::Import && self.names_value(id)) {
                needs.insert(home);
            }
            let follow = match kind {
                Kind::Function | Kind::Import => true,
                // Computed by then, unless it is one of `ns`'s own.
                Kind::Value => started.contains(&id),
                Kind::Type => through_types,
                Kind::Other => false,
            };
            if follow {
                pending.extend(
                    self.reads(id)
                        .iter()
                        .filter(|(_, through_type)| through_types || !through_type)
                        .map(|(read, _)| *read),
                );
            }
        }
        needs
    }
}

/// The namespaces of `program` in the order their bindings should run.
pub(super) fn initialization_order(program: &Program) -> Vec<(&NsPath, &Namespace)> {
    let entries: Vec<_> = program.namespaces.iter().collect();
    let mut bindings = Bindings::of(&entries);
    let mut own: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    for (id, binding) in bindings.all.iter().enumerate() {
        own[binding.home].push(id);
    }
    let needs: Vec<AHashSet<usize>> = (0..entries.len())
        .map(|ns| bindings.needs(&own[ns], ns, true))
        .collect();
    let group = groups(&needs);

    // Take the earliest namespace whose needs have all run; when every
    // namespace left waits on another, take one of a group that waits only
    // on itself.
    let mut placed = vec![false; entries.len()];
    let mut order = Vec::with_capacity(entries.len());
    let mut certain: AHashMap<usize, AHashSet<usize>> = AHashMap::new();
    while order.len() < entries.len() {
        let left = || (0..entries.len()).filter(|&ns| !placed[ns]);
        let next = left()
            .find(|&ns| needs[ns].iter().all(|&need| placed[need]))
            .or_else(|| {
                let waiting: AHashSet<usize> = left()
                    .filter(|&ns| {
                        needs[ns]
                            .iter()
                            .any(|&need| !placed[need] && group[need] != group[ns])
                    })
                    .map(|ns| group[ns])
                    .collect();
                let ready: Vec<usize> =
                    left().filter(|&ns| !waiting.contains(&group[ns])).collect();
                ready
                    .iter()
                    .copied()
                    .find(|&ns| {
                        certain
                            .entry(ns)
                            .or_insert_with(|| bindings.needs(&own[ns], ns, false))
                            .iter()
                            .all(|&need| placed[need])
                    })
                    .or_else(|| ready.first().copied())
            })
            .or_else(|| left().next())
            .expect("an unplaced namespace remains");
        placed[next] = true;
        order.push(entries[next]);
    }
    order
}

/// The number of each node's group: nodes that need each other, directly or
/// through others, share one (the strongly connected components, by
/// Kosaraju's algorithm).
fn groups(needs: &[AHashSet<usize>]) -> Vec<usize> {
    fn visit(node: usize, next: &[Vec<usize>], seen: &mut [bool], done: &mut Vec<usize>) {
        let mut path = vec![(node, 0)];
        seen[node] = true;
        while let Some((node, at)) = path.last_mut() {
            match next[*node].get(*at) {
                Some(&child) => {
                    *at += 1;
                    if !seen[child] {
                        seen[child] = true;
                        path.push((child, 0));
                    }
                }
                None => {
                    done.push(*node);
                    path.pop();
                }
            }
        }
    }
    let forward: Vec<Vec<usize>> = needs
        .iter()
        .map(|needs| needs.iter().copied().collect())
        .collect();
    let mut back: Vec<Vec<usize>> = vec![Vec::new(); needs.len()];
    for (node, needs) in forward.iter().enumerate() {
        needs.iter().for_each(|&need| back[need].push(node));
    }
    let mut finished = Vec::with_capacity(needs.len());
    let mut seen = vec![false; needs.len()];
    for node in 0..needs.len() {
        if !seen[node] {
            visit(node, &forward, &mut seen, &mut finished);
        }
    }
    let mut group = vec![usize::MAX; needs.len()];
    let mut seen = vec![false; needs.len()];
    for &node in finished.iter().rev() {
        if !seen[node] {
            let mut members = Vec::new();
            visit(node, &back, &mut seen, &mut members);
            members.iter().for_each(|&member| group[member] = node);
        }
    }
    group
}
