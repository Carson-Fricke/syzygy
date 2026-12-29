//! Runs one `exec` script in a QuickJS runtime of its own: an ES module with
//! no file system, network or module loader, bounded in time, memory, stack
//! and nested calls. Behaviour follows openai/codex rust-v0.179.0,
//! codex-rs/code-mode-runtime (Apache-2.0).

use std::{
    cell::{Cell as Flag, RefCell},
    collections::BTreeSet,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::Engine as _;
use rquickjs::{
    Coerced, Context, Ctx, Error, FromJs, Function, Module, Object, Promise, Runtime,
    String as Text, Value as Js, promise::PromiseState,
};
use runtime::{
    contracts::model::Part,
    engine::{ToolContext, ToolOutcome, ToolSet},
};
use serde_json::{Value, json};

use super::{
    cell::{Cell, End, LIFETIME},
    describe::{Nested, Returns, identifier},
    store,
};
use crate::codex::image_url;
use syzygy_local_tools::files::image_type;

const MEMORY: usize = 32 * 1024 * 1024;
const STACK: usize = 512 * 1024;
/// The worker thread's stack, which holds QuickJS's and the nested tools'.
pub const THREAD_STACK: usize = 4 * 1024 * 1024;
const NESTED_CALLS: u32 = 128;

const PRELUDE: &str = include_str!("prelude.js");
const REMOTE_IMAGE: &str = "Tool call failed: remote image URLs are not supported in tool outputs. Pass a base64 data URI instead";
const INVALID_IMAGE: &str =
    "Tool call failed: invalid image output. Pass a base64 data URI instead";

/// A script's surroundings: the tools it can call and the call it answers.
pub struct Script {
    pub cell: Arc<Cell>,
    pub parent: ToolContext,
    pub handlers: Arc<ToolSet>,
    pub tools: Arc<[Nested]>,
}

/// What the script's functions share while it runs.
struct Running {
    script: Script,
    calls: Flag<u32>,
    pending: RefCell<Vec<Call>>,
    /// Due timeouts, by when they are due and then by age.
    timeouts: RefCell<BTreeSet<(Instant, u64)>>,
    /// Set once the script has to end: by `exit`, or by a tool that ends
    /// the turn. No function has an effect after it.
    end: RefCell<Option<End>>,
}

struct Call {
    id: u32,
    name: String,
    input: Value,
}

impl Script {
    pub fn run(self, code: &str) -> End {
        let running = Rc::new(Running {
            script: self,
            calls: Flag::new(0),
            pending: RefCell::default(),
            timeouts: RefCell::default(),
            end: RefCell::default(),
        });
        let result = running.evaluate(code);
        // `exit` and a hand-off unwind the script with an error of their own.
        if let Some(end) = running.end.take() {
            return end;
        }
        match result {
            Ok(()) => End::Completed,
            Err(error) => End::Failed(error),
        }
    }
}

impl Running {
    fn halted(&self) -> bool {
        self.end.borrow().is_some()
    }

    fn evaluate(self: &Rc<Self>, code: &str) -> Result<(), String> {
        let failed = |error: Error| error.to_string();
        let runtime = Runtime::new().map_err(failed)?;
        runtime.set_memory_limit(MEMORY);
        runtime.set_max_stack_size(STACK);
        let running = Rc::clone(self);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            running.halted() || running.script.cell.stopped().is_some()
        })));
        let context = Context::full(&runtime).map_err(failed)?;
        let result = context.with(|js| {
            let fire = self.install(&js).map_err(|error| thrown(&js, error))?;
            let main = Module::evaluate(js.clone(), "exec_main.mjs", code)
                .map_err(|error| self.reason(&js, error))?;
            self.finish(&js, &main, &fire)
        });
        runtime.set_interrupt_handler(None);
        result
    }

    /// Why the script stopped with `error`: the limit it ran into, or what
    /// it threw.
    fn reason(&self, js: &Ctx<'_>, error: Error) -> String {
        let text = thrown(js, error);
        self.script.cell.stopped().unwrap_or(text)
    }

    /// Run jobs and timeouts until the script's module has settled.
    fn finish<'js>(
        &self,
        js: &Ctx<'js>,
        main: &Promise<'js>,
        fire: &Function<'js>,
    ) -> Result<(), String> {
        loop {
            loop {
                if self.halted() {
                    return Ok(());
                }
                if let Some(reason) = self.script.cell.stopped() {
                    return Err(reason);
                }
                if !js.execute_pending_job() {
                    break;
                }
            }
            match main.state() {
                PromiseState::Resolved => return Ok(()),
                PromiseState::Rejected => {
                    let error = main.result::<Js<'js>>().and_then(Result::err);
                    return Err(thrown(js, error.unwrap_or(Error::Unknown)));
                }
                PromiseState::Pending => {}
            }
            // JS has run up to its awaits. Only calls already submitted can
            // overlap. Return to the job queue after every batch.
            if !self.pending.borrow().is_empty() {
                self.dispatch(js, fire)?;
                continue;
            }
            let next = self.timeouts.borrow().first().copied();
            let Some(timeout @ (due, id)) = next else {
                return Err("the script awaits a promise that nothing can settle".into());
            };
            self.script.cell.sleep(due);
            if Instant::now() >= due {
                self.timeouts.borrow_mut().remove(&timeout);
                fire.call::<_, ()>((id,))
                    .map_err(|error| self.reason(js, error))?;
            }
        }
    }

    /// Install the helpers and tools. Gives the function that runs a due
    /// timeout.
    fn install<'js>(self: &Rc<Self>, js: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
        let host = Object::new(js.clone())?;
        // Every function refuses once the script has ended, so what it does
        // while unwinding has no effect.
        macro_rules! host {
            ($name:literal, |$running:ident, $ctx:ident $(, $arg:ident: $type:ty)*| $body:expr) => {{
                let $running = Rc::clone(self);
                let function = move |$ctx: Ctx<'js> $(, $arg: $type)*| {
                    if $running.halted() {
                        return Err(throw(&$ctx, "exec has ended"));
                    }
                    let result: Result<_, String> = $body;
                    result.map_err(|error| throw(&$ctx, &error))
                };
                host.set($name, Function::new(js.clone(), function)?)?;
            }};
        }
        host!("text", |running, _ctx, text: String| {
            running.script.cell.text(text);
            Ok(())
        });
        host!("notify", |running, _ctx, text: String| {
            running.script.cell.text(text.clone());
            running.script.parent.notify(text).map_err(|e| e.message)
        });
        host!("image", |running, _ctx, url: String| running.image(&url));
        host!("store", |running, _ctx, key: String, value: String| {
            store::set(&running.script.parent, key, value)
        });
        host!("load", |running, _ctx, key: String| store::get(
            &running.script.parent,
            &key
        ));
        host!("yield", |running, _ctx| {
            running.script.cell.yield_now();
            Ok(())
        });
        host!("schedule", |running, _ctx, id: u64, delay: f64| {
            let delay = Duration::try_from_secs_f64(delay / 1000.0).unwrap_or(LIFETIME);
            let due = Instant::now() + delay.min(LIFETIME);
            running.timeouts.borrow_mut().insert((due, id));
            Ok(())
        });
        host!("clear", |running, _ctx, id: u64| {
            running
                .timeouts
                .borrow_mut()
                .retain(|(_, timeout)| *timeout != id);
            Ok(())
        });
        host!("exit", |running, _ctx| {
            running.end.replace(Some(End::Completed));
            Err::<(), _>("exec has ended".into())
        });
        host!("call", |running, _ctx, name: String, input: String| {
            running.enqueue(name, &input)
        });
        let catalog: Vec<Value> = self
            .script
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "global": identifier(tool.name()),
                    "name": tool.name(),
                    "freeform": tool.freeform(),
                    "description": tool.describe(),
                })
            })
            .collect();
        let catalog = js.json_parse(Value::from(catalog).to_string())?;
        js.eval::<Function<'js>, _>(PRELUDE)?.call((host, catalog))
    }

    fn enqueue(&self, name: String, input: &str) -> Result<u32, String> {
        if let Some(reason) = self.script.cell.stopped() {
            return Err(reason);
        }
        if !self.script.tools.iter().any(|t| t.name() == name) {
            return Err("unknown nested tool".into());
        }
        if self.calls.get() >= NESTED_CALLS {
            return Err(format!(
                "an exec script can make at most {NESTED_CALLS} tool calls"
            ));
        }
        let id = self.calls.get() + 1;
        self.calls.set(id);
        let input = serde_json::from_str(input)
            .map_err(|error| format!("tool `{name}` got invalid arguments: {error}"))?;
        self.pending.borrow_mut().push(Call { id, name, input });
        Ok(id)
    }

    fn dispatch<'js>(&self, js: &Ctx<'js>, fire: &Function<'js>) -> Result<(), String> {
        let script = &self.script;
        let mut queue = self.pending.borrow_mut();
        let count = runtime::tools::batch_len(&queue, |call| {
            call.input
                .as_object()
                .is_some_and(|args| script.handlers.independent(&call.name, args))
        });
        let calls: Vec<_> = queue.drain(..count).collect();
        drop(queue);
        // Only owned Rust data crosses the thread boundary. Tool effects
        // and promise resolutions stay in request order on the JS thread.
        let outcomes = runtime::tools::run_independent(&calls, |call| {
            let watched = script.cell.clone();
            syzygy_local_tools::approve::while_active(
                move || watched.stopped().is_none(),
                || {
                    script
                        .handlers
                        .nested(&script.parent, call.id, &call.name, call.input.clone())
                },
            )
        });
        for (call, outcome) in calls.into_iter().zip(outcomes) {
            let result = outcome
                .map_err(|e| e.message)
                .and_then(|outcome| self.answer(&call.name, outcome));
            if self.halted() {
                break;
            }
            let ok = result.is_ok();
            let value = result.unwrap_or_else(Value::String);
            let value = js
                .json_parse(value.to_string())
                .map_err(|e| self.reason(js, e))?;
            fire.call::<_, ()>((call.id, ok, value))
                .map_err(|e| self.reason(js, e))?;
        }
        Ok(())
    }

    fn answer(&self, name: &str, mut outcome: ToolOutcome) -> Result<Value, String> {
        self.script.cell.record(&mut outcome);
        if outcome.terminal || outcome.pending.is_some() {
            self.end.replace(Some(End::Handed(Box::new(outcome))));
            return Err("exec has ended".into());
        }
        if !outcome.ok {
            return Err(outcome.text);
        }
        let object = self
            .script
            .tools
            .iter()
            .any(|tool| tool.name() == name && tool.returns != Returns::Text);
        if object {
            return Ok(outcome.result.into());
        }
        let parts = outcome.parts.iter().map(|part| match part {
            Part::Image { media_type, data } => image_url(media_type, data),
            part => part.to_text(),
        });
        let items: Vec<String> = std::iter::once(outcome.text)
            .chain(parts)
            .filter(|item| !item.trim().is_empty())
            .collect();
        Ok(items.join("\n").into())
    }

    /// Emit the image in a data URL, if a model can read it.
    fn image(&self, url: &str) -> Result<(), String> {
        let (scheme, rest) = url.split_once(':').ok_or(INVALID_IMAGE)?;
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            return Err(REMOTE_IMAGE.into());
        }
        let data = rest
            .split_once(',')
            .filter(|(kind, _)| scheme.eq_ignore_ascii_case("data") && kind.ends_with(";base64"))
            .map(|(_, data)| data)
            .ok_or(INVALID_IMAGE)?;
        let media_type = base64::engine::general_purpose::STANDARD
            .decode(data)
            .ok()
            .and_then(|bytes| image_type(&bytes))
            .ok_or(INVALID_IMAGE)?;
        self.script.cell.image(media_type, data)
    }
}

/// Throw `message` as a plain string, as Codex's helpers do.
fn throw(js: &Ctx<'_>, message: &str) -> Error {
    match Text::from_str(js.clone(), message) {
        Ok(text) => js.throw(text.into_value()),
        Err(error) => error,
    }
}

/// What was thrown, as text: an error with its stack, anything else as a
/// string.
fn thrown(js: &Ctx<'_>, error: Error) -> String {
    if !error.is_exception() {
        return error.to_string();
    }
    let value = js.catch();
    let stack = value
        .as_object()
        .and_then(|object| object.get::<_, String>("stack").ok());
    let text = Coerced::<String>::from_js(js, value)
        .map_or("unknown code mode exception".into(), |text| text.0);
    match stack {
        Some(stack) => format!("{text}\n{stack}").trim_end().to_owned(),
        None => text,
    }
}
