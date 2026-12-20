//! Random operation sequences, crashed at every file operation and compared
//! with an in-memory model.
//!
//! The model is a map from path to content. After each step the live store must
//! match it, and [`explore`] checks that every crash recovers to the state
//! before or after the interrupted step.

use std::cell::RefCell;

use proptest::prelude::*;

use super::*;

const NAMES: [&str; 3] = ["a.md", "b.md", "c.md"];

#[derive(Debug, Clone)]
enum Op {
    Upsert {
        name: usize,
        body: usize,
    },
    Remove {
        name: usize,
    },
    /// Closes the store and opens it again, as a restarting process would.
    Reopen,
    EnableLog,
}

/// Each body is a different size, so some spill onto more pages than others.
fn content(name: usize, body: usize) -> String {
    let section = format!("## {}\n\ntext {body}\n\n", NAMES[name]);
    format!("# {}\n\n{}", NAMES[name], section.repeat(1 + body * 120))
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..NAMES.len(), 0..3usize).prop_map(|(name, body)| Op::Upsert { name, body }),
        2 => (0..NAMES.len()).prop_map(|name| Op::Remove { name }),
        1 => Just(Op::Reopen),
        1 => Just(Op::EnableLog),
    ]
}

thread_local! {
    static SCRIPT: RefCell<Vec<Op>> = const { RefCell::new(Vec::new()) };
}

type Model = BTreeMap<String, String>;

/// Paths with their block types and text, ignoring ids.
fn shown(s: &mut DocumentStore) -> BTreeMap<String, String> {
    s.load_all_blocks().unwrap();
    s.documents()
        .iter()
        .map(|d| {
            let path = d.path.as_ref().expect("every document has a path");
            (
                path.display().to_string(),
                format!(
                    "{:?}",
                    d.blocks
                        .iter()
                        .map(|b| (&b.block_type, &b.content))
                        .collect::<Vec<_>>()
                ),
            )
        })
        .collect()
}

/// What a store holding exactly `model` shows.
fn expected(model: &Model) -> BTreeMap<String, String> {
    let mut reference = DocumentStore::new();

    for (path, text) in model {
        reference.upsert_document(Path::new(path), text).unwrap();
    }

    shown(&mut reference)
}

fn run(root: &Path, mark: &mut dyn FnMut()) {
    let db = root.join(DB);
    let mut model = Model::new();
    let mut store = DocumentStore::open(&db).unwrap();

    for op in SCRIPT.with(|s| s.borrow().clone()) {
        match op {
            Op::Upsert { name, body } => {
                let text = content(name, body);
                store
                    .upsert_document(Path::new(NAMES[name]), &text)
                    .unwrap();
                model.insert(NAMES[name].into(), text);
            }
            Op::Remove { name } => {
                let was_there = store.remove_document(Path::new(NAMES[name])).unwrap();
                assert_eq!(was_there, model.remove(NAMES[name]).is_some());
            }
            Op::Reopen => {
                drop(store);
                store = DocumentStore::open(&db).unwrap();
            }
            Op::EnableLog => {
                if !wal::path_for(&db).exists() {
                    store.enable_wal().unwrap();
                }
            }
        }

        assert_eq!(shown(&mut store), expected(&model), "after {op:?}");
        mark();
    }
}

fn explore_script(script: Vec<Op>) {
    SCRIPT.with(|s| *s.borrow_mut() = script);
    explore(Workload {
        setup: |root| DocumentStore::new().save(root.join(DB)).unwrap(),
        run,
        ..Default::default()
    });
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 6,
        max_shrink_iters: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn random_operations_recover_to_the_state_before_or_after_the_crash(
        script in proptest::collection::vec(arb_op(), 1..6)
    ) {
        // `explore` needs at least one mutation to record.
        prop_assume!(script.iter().any(|op| matches!(op, Op::Upsert { .. })));
        explore_script(script);
    }
}

/// A sequence that fixes the model's expectations without randomness.
#[test]
fn a_fixed_sequence_matches_the_model() {
    explore_script(vec![
        Op::Upsert { name: 0, body: 1 },
        Op::EnableLog,
        Op::Reopen,
        Op::Upsert { name: 1, body: 2 },
        Op::Remove { name: 0 },
        Op::Upsert { name: 0, body: 0 },
    ]);
}
