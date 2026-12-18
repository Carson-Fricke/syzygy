//! Names, grammar and cell protocol follow openai/codex rust-v0.179.0,
//! codex-rs/core/src/tools/code_mode/{execute,wait}_spec.rs (Apache-2.0).
//! Each cell owns a bounded QuickJS runtime with no filesystem or module loader.
use rquickjs::{Context, Function, Runtime};
use runtime::engine::{
    Operation, ToolContext, ToolError, ToolFailure, ToolOutcome, ToolSet,
    configuration::{Declaration, RegisteredTool},
};
use serde_json::{Map, Value, json};
use std::rc::Rc;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const GRAMMAR: &str = r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#;
const LIFETIME: Duration = Duration::from_secs(120);
const OUTPUT: usize = 512 * 1024;
type Key = (String, String, String);
struct Running {
    resume: mpsc::Sender<bool>,
    events: mpsc::Receiver<(ToolOutcome, bool)>,
    expires: Instant,
}
static CELLS: LazyLock<Mutex<HashMap<Key, Running>>> = LazyLock::new(Default::default);

pub fn package(tools: &[Declaration], handlers: Arc<ToolSet>) -> Vec<RegisteredTool> {
    let declarations = json!(tools).to_string();
    let names = json!(tools.iter().map(Declaration::name).collect::<Vec<_>>()).to_string();
    let exec = RegisteredTool {
        declaration: Declaration::Freeform {
            name: "exec".into(),
            description: format!(
                "Run JavaScript with top-level await. Use text(value), await tools.name(arguments), and await yield_control() to pause until wait. No filesystem, network or modules are exposed in JavaScript. Tool declarations:\n{declarations}"
            ),
            grammar: Some(json!({"type":"grammar","syntax":"lark","definition":GRAMMAR})),
        },
        operation: Operation::Execute,
        handler: Arc::new(move |ctx: &ToolContext, args: &Map<String, Value>| {
            let source = args["input"].as_str().ok_or("missing source")?.to_owned();
            let id = crate::process::random_id(20, b"0123456789abcdef");
            let (events, receive) = mpsc::channel();
            let (resume, resumed) = mpsc::channel();
            let expires = Instant::now() + LIFETIME;
            let toolset = handlers.clone();
            let names = names.clone();
            let parent = ctx.clone();
            thread::Builder::new()
                .stack_size(4 * 1024 * 1024)
                .spawn(move || {
                    let runner = Runner {
                        parent,
                        toolset,
                        events,
                        resumed,
                        expires,
                    };
                    runner.run(&source, &names);
                })
                .map_err(|e| ToolError::new(e.to_string()))?;
            receive_cell(
                ctx,
                id,
                Running {
                    events: receive,
                    resume,
                    expires,
                },
            )
        }),
    };
    let wait = RegisteredTool {
        declaration: Declaration::Function {
            name: "wait".into(),
            description: "Resume a yielded JavaScript cell and return its next output.".into(),
            schema: json!({"type":"object","properties":{"cell_id":{"type":"string"},"yield_time_ms":{"type":"number"},"max_tokens":{"type":"number"},"terminate":{"type":"boolean"}},"required":["cell_id"],"additionalProperties":false}),
            strict: false,
        },
        operation: Operation::Execute,
        handler: Arc::new(|ctx: &ToolContext, args: &Map<String, Value>| {
            let id = args["cell_id"]
                .as_str()
                .ok_or("missing cell id")?
                .to_string();
            let cell = CELLS
                .lock()
                .map_err(|_| "cell lock failed")?
                .remove(&key(ctx, &id))
                .ok_or("unknown or expired cell")?;
            let terminate = args.get("terminate") == Some(&Value::Bool(true));
            cell.resume.send(!terminate).map_err(|_| "expired cell")?;
            if terminate {
                return Ok(ToolOutcome::ok("Cell terminated"));
            }
            receive_cell(ctx, id, cell)
        }),
    };
    vec![exec, wait]
}
fn key(ctx: &ToolContext, id: &str) -> Key {
    (ctx.workspace.clone(), ctx.conversation.clone(), id.into())
}
fn receive_cell(ctx: &ToolContext, id: String, cell: Running) -> Result<ToolOutcome, ToolError> {
    let (mut result, paused) = cell
        .events
        .recv_timeout(cell.expires.saturating_duration_since(Instant::now()))
        .map_err(|_| "cell expired or stopped")?;
    if paused {
        let mut cells = CELLS.lock().map_err(|_| "cell lock failed")?;
        cells.retain(|_, c| c.expires > Instant::now());
        if cells.len() >= 64 {
            return Err("too many suspended cells".into());
        }
        result
            .text
            .push_str(&format!("\nScript running with cell ID {id}"));
        cells.insert(key(ctx, &id), cell);
    }
    Ok(result)
}
struct Runner {
    parent: ToolContext,
    toolset: Arc<ToolSet>,
    events: mpsc::Sender<(ToolOutcome, bool)>,
    resumed: mpsc::Receiver<bool>,
    expires: Instant,
}
impl Runner {
    fn run(self, source: &str, names: &str) {
        let outcome = Rc::new(RefCell::new(ToolOutcome::ok("")));
        let events = self.events.clone();
        let result = Rc::new(self).evaluate(outcome.clone(), source, names);
        let mut answer = outcome.take();
        if let Err(message) = result
            && !answer.terminal
            && answer.pending.is_none()
        {
            answer.ok = false;
            answer.failure = Some(ToolFailure::new("javascript", &message));
            answer.text.push_str(&message);
        }
        let _ = events.send((answer, false));
    }
    fn evaluate(
        self: Rc<Self>,
        out: Rc<RefCell<ToolOutcome>>,
        source: &str,
        names: &str,
    ) -> Result<(), String> {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        let deadline = self.expires;
        rt.set_memory_limit(32 * 1024 * 1024);
        rt.set_max_stack_size(512 * 1024);
        rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
        let context = Context::full(&rt).map_err(|e| e.to_string())?;
        let count = Cell::new(0);
        let stopped = Rc::new(Cell::new(false));
        context.with(|js|{
            let evaluate=||->rquickjs::Result<()>{
                let globals=js.globals();
                let printed=out.clone();
                globals.set("__print",Function::new(js.clone(),move |s:String|{
                    let mut o=printed.borrow_mut();
                    if o.text.len()+s.len()<OUTPUT{o.text.push_str(&s);o.text.push('\n')}
                })?)?;
                let runner=self.clone();let paused=out.clone();let halt=stopped.clone();
                globals.set("__pause",Function::new(js.clone(),move ||{
                    if halt.get(){return false}
                    let partial=paused.replace(ToolOutcome::ok(""));
                    let resume=runner.events.send((partial,true)).is_ok()&&runner.resumed.recv_timeout(deadline.saturating_duration_since(Instant::now()))==Ok(true);
                    if !resume{halt.set(true)}
                    resume
                })?)?;
                globals.set("__invoke",Function::new(js.clone(),move |name:String,s:String|{
                    if stopped.get()||count.get()>=128||Instant::now()>=deadline{return json!({"error":"execution stopped"}).to_string()}
                    count.set(count.get()+1);
                    let args=match serde_json::from_str(&s){Ok(v)=>v,Err(_)=>return json!({"error":"invalid arguments"}).to_string()};
                    match self.toolset.nested(&self.parent,count.get(),&name,args){
                        Err(e)=>json!({"error":e.message}),
                        Ok(mut nested)=>{
                            let value=json!({"ok":nested.ok,"output":nested.text,"result":nested.result});
                            let mut o=out.borrow_mut();
                            o.effects.append(&mut nested.effects);
                            o.parts.append(&mut nested.parts);
                            o.appends.append(&mut nested.appends);
                            if nested.terminal||nested.pending.is_some(){
                                stopped.set(true);
                                o.terminal=nested.terminal;
                                o.pending=nested.pending;
                                o.text.push_str(&nested.text)
                            }
                            value
                        }
                    }.to_string()
                })?)?;
                js.eval::<(),_>(format!(r#"
                    globalThis.text = value => __print(typeof value === 'string' ? value : JSON.stringify(value));
                    globalThis.tools = Object.create(null);
                    for (const name of {names}) tools[name] = async (args={{}}) => {{
                        const reply=JSON.parse(__invoke(name, JSON.stringify(args)));
                        if(reply.error) throw Error(reply.error);
                        return reply;
                    }};
                    globalThis.yield_control = async () => {{ if(!__pause()) throw Error("Cell stopped") }};
                "#))?;
                let promise=js.eval::<rquickjs::Promise,_>(format!("(async()=>{{\n{source}\n}})()"))?;
                promise.finish::<()>()
            };
            evaluate().map_err(|e|if e.is_exception(){format!("JavaScript error: {:?}",js.catch())}else{e.to_string()})
        })
    }
}
