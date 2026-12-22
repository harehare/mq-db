//! `mq()`: runs an mq program over Markdown text.

use crate::sql::value::Value;
use mq_lang::{CompiledProgram, DefaultEngine, parse_markdown_input};
use rustc_hash::FxHashMap;

pub(super) fn mq(args: &[Value]) -> Value {
    if args.len() < 2 {
        return Value::Null;
    }

    match (args[0].as_str(), args[1].as_text()) {
        (Some(program), Some(content)) => eval_mq_scalar(program, &content),
        _ => Value::Null,
    }
}

/// Distinct programs an engine compiles before it is replaced: each compile
/// grows its token arena.
const MQ_PROGRAM_CAP: usize = 32;

struct MqCache {
    engine: DefaultEngine,
    /// `None` for a program that failed to compile.
    programs: FxHashMap<String, Option<CompiledProgram>>,
}

impl MqCache {
    fn new() -> Self {
        let mut engine = DefaultEngine::default();
        engine.load_builtin_module();
        Self {
            engine,
            programs: FxHashMap::default(),
        }
    }
}

thread_local! {
    static MQ_CACHE: std::cell::RefCell<Option<MqCache>> = const { std::cell::RefCell::new(None) };
}

fn eval_mq_scalar(program: &str, content: &str) -> Value {
    // Unlike `eval`, `eval_compiled` passes the input through for an empty program.
    if program.is_empty() {
        return Value::Null;
    }

    let Ok(input) = parse_markdown_input(content) else {
        return Value::Null;
    };

    MQ_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        if cache.as_ref().is_some_and(|c| {
            c.programs.len() >= MQ_PROGRAM_CAP && !c.programs.contains_key(program)
        }) {
            *cache = None;
        }

        let MqCache { engine, programs } = cache.get_or_insert_with(MqCache::new);

        if !programs.contains_key(program) {
            let compiled = engine.compile(program).ok();
            programs.insert(program.to_string(), compiled);
        }

        let Some(compiled) = &programs[program] else {
            return Value::Null;
        };
        let Ok(output) = engine.eval_compiled(compiled, input.into_iter()) else {
            return Value::Null;
        };
        let parts: Vec<String> = output
            .compact()
            .into_iter()
            .map(|v| v.to_string())
            .collect();

        if parts.is_empty() {
            Value::Null
        } else {
            Value::str(parts.join("\n"))
        }
    })
}
