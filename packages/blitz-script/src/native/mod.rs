//! Bounded Rust script guest operating directly on a borrowed Blitz document.
//!
//! Source is parsed into retained syntax trees. Embedder resources cross the
//! typed bridge; no source strings are synthesized for host operations.

use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Waker;

use crate::DiagnosticEntry;
use crate::native_host::NativeIntrinsic;
use blitz_dom::{BaseDocument, NodeId};

mod buffer;
mod builtins;
mod date;
mod dom;
mod events;
mod exec;
mod message;
mod proxy;
mod regexp;
mod runtime;
pub mod syntax;
mod value;
mod web;
pub use runtime::NativeStorageBridge;
pub use value::{Env, Environment, Error, Function, Object, Property, Result, Value};

/// A rooted, already parsed callback ready for execution on its owning realm.
#[derive(Clone)]
pub struct HostJob {
    pub callback: Value,
    pub this: Value,
    pub args: Vec<Value>,
}

/// Embedder-owned resources used by one guest and its live document.
///
/// Returning `None` leaves an operation to the standard guest bindings. The
/// embedder queues callbacks instead of re-entering an already borrowed guest.
pub trait RuntimeBridge: 'static {
    fn install(&mut self, _global: &Value) -> Result<()> {
        Ok(())
    }
    fn get(
        &mut self,
        _document: &mut BaseDocument,
        _receiver: &Value,
        _key: &str,
    ) -> Result<Option<Value>> {
        Ok(None)
    }
    fn set(
        &mut self,
        _document: &mut BaseDocument,
        _receiver: &Value,
        _key: &str,
        _value: Value,
    ) -> Result<bool> {
        Ok(false)
    }
    fn call(
        &mut self,
        _document: &mut BaseDocument,
        _name: &str,
        _this: Value,
        _arguments: Vec<Value>,
        _construct: bool,
    ) -> Result<Option<Value>> {
        Ok(None)
    }
    fn poll(
        &mut self,
        _document: &mut BaseDocument,
        _waker: Option<&Waker>,
        _run_timers: bool,
    ) -> Result<Vec<HostJob>> {
        Ok(Vec::new())
    }
    fn has_pending_jobs(&self) -> bool {
        false
    }
    fn pending_task_count(&self) -> u64 {
        u64::from(self.has_pending_jobs())
    }
    fn wait_for_work(&mut self) -> Result<()> {
        Ok(())
    }
    fn teardown(&mut self) {}
}

const DEFAULT_STEP_BUDGET: usize = 64_000_000;

/// Parse `CHUZZ_STEP_BUDGET` or fall back to the default step budget.
fn parse_step_budget(value: Option<&str>) -> usize {
    value
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|budget| *budget > 0)
        .unwrap_or(DEFAULT_STEP_BUDGET)
}

/// One realm's step budget; overridable with `CHUZZ_STEP_BUDGET` for tuning.
fn step_budget() -> usize {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    *BUDGET.get_or_init(|| parse_step_budget(std::env::var("CHUZZ_STEP_BUDGET").ok().as_deref()))
}

/// A persistent realm with bounded script entry and typed embedder bindings.
pub struct Guest<B: RuntimeBridge> {
    heap: Rc<std::cell::RefCell<value::RealmHeap>>,
    pub bridge: B,
    pub global: Value,
    pub env: Env,
    pub nodes: BTreeMap<NodeId, Value>,
    pub jobs: VecDeque<HostJob>,
    microtasks: VecDeque<HostJob>,
    pub callbacks: BTreeMap<u64, Value>,
    pub next_callback: u64,
    pub scope_id: u64,
    pub generation: u64,
    pub steps: usize,
    await_resumptions: usize,
    message_clone_depth: usize,
    pending_message_bytes: Rc<std::cell::Cell<usize>>,
    pub depth: usize,
    call_stack: Vec<String>,
    pub disposed: bool,
    pub visible: bool,
    pub frozen: bool,
    pub ready_state: String,
    pub console: Vec<DiagnosticEntry>,
    pub errors: Vec<DiagnosticEntry>,
    pub ipc_handler: Option<Box<dyn Fn(String)>>,
    pub intrinsics: BTreeMap<String, NativeIntrinsic<Self>>,
}

/// A statically typed owner used by the document runtime driver.
pub struct GuestHost<B: RuntimeBridge>(pub Guest<B>);

/// Compact recursive description of a value for `CHUZZ_TRACE_BYTE` call
/// traces: kind, primitive text, and a bounded shallow dump of object
/// fields. Only called when tracing is enabled.
fn describe_trace_value(value: &Value, depth: usize) -> String {
    match value {
        Value::Undefined => "undefined".into(),
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(n) => format!("{n}"),
        Value::String(_) => format!(
            "{:?}",
            value.text().chars().take(32).collect::<String>()
        ),
        Value::Object(object) => {
            let object = object.borrow();
            if depth == 0 {
                return format!("<{}>", object.kind);
            }
            if let Some(binary) = object.binary_items() {
                let items: Vec<String> = binary
                    .iter()
                    .take(6)
                    .map(|item| describe_trace_value(item, depth - 1))
                    .collect();
                return format!(
                    "[{}:binary_len={} items={items:?}]",
                    object.kind,
                    binary.len()
                );
            }
            if object.kind == "Array" || !object.indexed.is_empty() {
                let items: Vec<String> = object
                    .indexed
                    .iter()
                    .take(6)
                    .map(|item| describe_trace_value(item, depth - 1))
                    .collect();
                let extra: Vec<String> = object
                    .props
                    .iter()
                    .take(4)
                    .map(|(key, property)| {
                        format!("{key}={}", describe_trace_value(&property.value, depth.saturating_sub(1)))
                    })
                    .collect();
                return format!(
                    "[{}:len={} items={items:?} props={extra:?}]",
                    object.kind,
                    object.indexed.len()
                );
            }
            let fields: Vec<String> = object
                .props
                .iter()
                .take(10)
                .map(|(key, property)| {
                    format!(
                        "{key}={}",
                        describe_trace_value(&property.value, depth.saturating_sub(1))
                    )
                })
                .collect();
            format!("{}({})", object.kind, fields.join(" "))
        }
    }
}

static NEXT_REALM: AtomicU64 = AtomicU64::new(1);
impl<B: RuntimeBridge> Guest<B> {
    pub fn new(bridge: B) -> Self {
        let scope_id = NEXT_REALM.fetch_add(1, Ordering::Relaxed);
        let heap = Rc::new(std::cell::RefCell::new(value::RealmHeap::default()));
        heap.borrow_mut().realm = scope_id;
        let _scope = value::HeapScope::enter(&heap);
        let global = Value::object("Global");
        let mut guest = Self {
            heap,
            bridge,
            global: global.clone(),
            env: Environment::new(None),
            nodes: BTreeMap::new(),
            jobs: VecDeque::new(),
            microtasks: VecDeque::new(),
            callbacks: BTreeMap::new(),
            next_callback: 1,
            scope_id,
            generation: 1,
            steps: 0,
            await_resumptions: 0,
            message_clone_depth: 0,
            pending_message_bytes: Rc::default(),
            depth: 0,
            call_stack: Vec::new(),
            disposed: false,
            visible: true,
            frozen: false,
            ready_state: "loading".into(),
            console: Vec::new(),
            errors: Vec::new(),
            ipc_handler: None,
            intrinsics: BTreeMap::new(),
        };
        for name in ["globalThis", "window", "self", "top", "parent"] {
            global.put(name, global.clone());
        }
        global.put("frameElement", Value::Null);
        global.put("undefined", Value::Undefined);
        global.put("NaN", Value::Number(f64::NAN));
        global.put("Infinity", Value::Number(f64::INFINITY));
        guest.install_builtins();
        guest.install_web();
        guest.install_dom();
        guest.install_events();
        guest.global.put("RegExp", Value::native("RegExp"));
        guest.global.put("WeakMap", Value::native("WeakMap"));
        guest.global.put("WeakSet", Value::native("WeakSet"));
        for name in ["RegExp", "WeakMap", "WeakSet", "Promise"] {
            let constructor = guest.global.get(name);
            let prototype = Value::object(name);
            if let Some(object) = prototype.as_object() {
                object.borrow_mut().prototype =
                    Some(guest.global.get("Object").get("prototype"));
            }
            constructor.put("prototype", prototype.clone());
            prototype.put("constructor", constructor);
        }
        guest
            .global
            .put("queueMicrotask", Value::native("Guest.queueMicrotask"));
        let console = Value::object("Console");
        for method in ["log", "info", "warn", "error", "debug"] {
            console.put(method, Value::native(format!("Console.{method}")));
        }
        guest.global.put("console", console);
        guest
    }
    pub(super) fn begin_execution(&mut self) {
        self.steps = 0;
        self.await_resumptions = 0;
    }
    pub(super) fn resume_after_await(&mut self) -> Result<()> {
        // A settled await resumes a new turn, bounded separately from the
        // synchronous instruction limit so repeated awaits cannot renew it forever.
        if self.await_resumptions >= 1_024 {
            return Err(Error::new(
                "RangeError",
                "await resumption budget exhausted",
            ));
        }
        self.await_resumptions += 1;
        self.steps = 0;
        Ok(())
    }
    pub fn tick(&mut self) -> Result<()> {
        if self.disposed {
            return Err(Error::new(
                "InvalidStateError",
                "script realm has been retired",
            ));
        }
        self.steps = self.steps.saturating_add(1);
        if self.steps > step_budget() {
            let mut message = String::from("script instruction budget exhausted");
            if std::env::var_os("CHUZZ_TRACE_WORKER").is_some() {
                let stack: Vec<String> = self.call_stack.iter().rev().take(20).cloned().collect();
                eprintln!("budget stack={stack:?}");
                message.push_str(&format!(" stack={stack:?}"));
            }
            return Err(Error::new("RangeError", message));
        }
        if self.steps & 0x3FF == 0 && self.heap.borrow_mut().exhausted() {
            return Err(Error::new(
                "QuotaExceededError",
                "realm allocation limit exceeded",
            ));
        }
        Ok(())
    }
    pub fn node(&mut self, id: NodeId) -> Value {
        self.nodes
            .entry(id)
            .or_insert_with(|| {
                let node = Value::object("Node");
                if let Some(object) = node.as_object() {
                    let mut object = object.borrow_mut();
                    object.payload = Some(Rc::new(id));
                    object.props.insert(
                        "__node".into(),
                        Property {
                            value: Value::string(id.as_u64().to_string()),
                            get: None,
                            set: None,
                            enumerable: false,
                        },
                    );
                }
                node
            })
            .clone()
    }
    pub fn queue(&mut self, callback: Value, this: Value, args: Vec<Value>) {
        self.jobs.push_back(HostJob {
            callback,
            this,
            args,
        });
    }
    pub fn queue_microtask(&mut self, callback: Value, this: Value, args: Vec<Value>) {
        self.microtasks.push_back(HostJob {
            callback,
            this,
            args,
        });
    }
    /// The registered `Constructor.prototype` object for built-in object
    /// kinds whose instances are created without a prototype field
    /// (`ArrayBuffer`, `DataView`, typed arrays, `Map`/`Set`, `Date`, ...).
    pub(super) fn builtin_prototype(&self, kind: &str) -> Option<Value> {
        let constructor = match kind {
            "ArrayBuffer" | "DataView" | "Map" | "Set" | "Date" | "Number" | "Boolean"
            | "Uint8Array" | "Uint8ClampedArray" | "Uint16Array" | "Uint32Array"
            | "Int8Array" | "Int16Array" | "Int32Array" | "Float32Array" | "Float64Array"
            | "WeakMap" | "WeakSet" | "Promise" | "RegExp" | "Error" | "TypeError"
            | "RangeError" | "ReferenceError" | "SyntaxError" => kind,
            "Function" | "Native" | "BoundFunction" => "Function",
            _ => return None,
        };
        let prototype = self.global.get(constructor).get("prototype");
        if prototype.kind() == "Object" || prototype.kind() == constructor {
            Some(prototype)
        } else {
            None
        }
    }

    pub fn get_property(
        &mut self,
        document: &mut BaseDocument,
        receiver: &Value,
        key: &str,
    ) -> Result<Value> {
        self.tick()?;
        if let Some(value) = self.proxy_get(document, receiver, key)? {
            return Ok(value);
        }
        if let Some(object) = receiver.as_object() {
            let property = {
                let object = object.borrow();
                if let Some(value) = object.binary_property(key) {
                    return Ok(value);
                }
                object.props.get(key).cloned()
            };
            if let Some(property) = property {
                if let Some(get) = property.get {
                    return self.call(document, get, receiver.clone(), Vec::new(), false);
                }
                return Ok(property.value);
            }
        }
        if key.parse::<usize>().is_ok() {
            match receiver {
                Value::String(units) => {
                    let index = key.parse::<usize>().unwrap_or(usize::MAX);
                    return Ok(units
                        .get(index)
                        .map_or(Value::Undefined, |unit| Value::String(Rc::from([*unit]))));
                }
                Value::Object(object)
                    if !object.borrow().indexed.is_empty()
                        || matches!(object.borrow().kind.as_str(), "Array" | "NodeList") =>
                {
                    return Ok(receiver.get(key));
                }
                _ => {}
            }
        }
        if let Some(value) = self.bridge.get(document, receiver, key)? {
            return Ok(value);
        }
        if let Some(value) = self.dom_get(document, receiver, key)? {
            return Ok(value);
        }
        if let Some(value) = self.web_get(document, receiver, key)? {
            return Ok(value);
        }
        if let Some(value) = self.events_get(document, receiver, key)? {
            return Ok(value);
        }
        if let Some(value) = self.regexp_get(receiver, key) {
            return Ok(value);
        }
        if let Some(value) = self.weak_get(receiver, key) {
            return Ok(value);
        }
        // Prototype-chain properties shadow the built-in prototype methods:
        // a user `toString`/`valueOf` defined on a constructor's prototype
        // must be found before the kind-based native fallback
        // (e.g. Object.prototype.toString).
        if let Some(object) = receiver.as_object() {
            if object.borrow().prototype.is_none() {
                if let Some(prototype) = self.builtin_prototype(&receiver.kind()) {
                    object.borrow_mut().prototype = Some(prototype);
                }
            }
            let mut prototype = object.borrow().prototype.clone();
            let mut remaining = 256usize;
            while let Some(value) = prototype {
                if remaining == 0 {
                    return Err(Error::new("RangeError", "prototype chain limit exceeded"));
                }
                remaining -= 1;
                let Some(object) = value.as_object() else {
                    break;
                };
                let property = object.borrow().props.get(key).cloned();
                if let Some(property) = property {
                    return if let Some(get) = property.get {
                        self.call(document, get, receiver.clone(), Vec::new(), false)
                    } else {
                        Ok(property.value)
                    };
                }
                prototype = object.borrow().prototype.clone();
            }
        }
        if let Some(value) = self.builtin_get(document, receiver, key)? {
            return Ok(value);
        }
        if matches!(receiver, Value::Null | Value::Undefined) {
            return Err(Error::type_error(format!(
                "cannot read {key} of {}",
                receiver.text()
            )));
        }
        Ok(Value::Undefined)
    }
    pub fn set_property(
        &mut self,
        document: &mut BaseDocument,
        receiver: &Value,
        key: &str,
        value: Value,
    ) -> Result<()> {
        self.tick()?;
        if receiver.kind() == "Proxy" {
            if !self.proxy_set(document, receiver, key, value)? {
                return Err(Error::type_error("Proxy set trap rejected assignment"));
            }
            return Ok(());
        }
        if let Some(object) = receiver.as_object() {
            let property = object.borrow().props.get(key).cloned();
            if let Some(property) = property {
                if let Some(set) = property.set {
                    self.call(document, set, receiver.clone(), vec![value], false)?;
                    return Ok(());
                }
                if property.get.is_some() {
                    return Err(Error::type_error("property has no setter"));
                }
            }
        }
        if self.bridge.set(document, receiver, key, value.clone())?
            || self.dom_set(document, receiver, key, value.clone())?
            || self.web_set(document, receiver, key, value.clone())?
            || self.events_set(document, receiver, key, value.clone())?
        {
            return Ok(());
        }
        if let Some(object) = receiver.as_object() {
            let prototype = object.borrow().prototype.clone();
            if let Some(prototype) = prototype {
                if let Some(object) = prototype.as_object() {
                    let setter = object.borrow().props.get(key).and_then(|p| p.set.clone());
                    if let Some(setter) = setter {
                        self.call(document, setter, receiver.clone(), vec![value], false)?;
                        return Ok(());
                    }
                }
            }
            receiver.put(key, value.clone());
            if receiver.same(&self.global) && self.env.borrow().bindings.contains_key(key) {
                self.env.borrow_mut().bindings.insert(key.into(), value);
            }
            return Ok(());
        }
        Err(Error::type_error("property assignment requires an object"))
    }
    pub fn call(
        &mut self,
        document: &mut BaseDocument,
        callee: Value,
        this: Value,
        args: Vec<Value>,
        construct: bool,
    ) -> Result<Value> {
        let label = if callee.kind() == "Native" {
            callee.get("__native").text()
        } else {
            let name = callee.get("name").text();
            let location = callee
                .as_object()
                .and_then(|object| object.borrow().function.clone())
                .and_then(|function| function.source_offset);
            match location {
                Some(offset) => format!(
                    "{} at byte {offset}",
                    if name == "undefined" || name.is_empty() {
                        "<anonymous>"
                    } else {
                        &name
                    }
                ),
                None => name,
            }
        };
        self.call_stack.push(label.clone());
        let str_trace = std::env::var_os("CHUZZ_TRACE_STR").is_some();
        let byte_trace = std::env::var("CHUZZ_TRACE_BYTE").ok();
        let watch_call = byte_trace
            .as_deref()
            .is_some_and(|needle| !needle.is_empty() && label.contains(needle));
        let arg_summary: Vec<String> = if str_trace || watch_call {
            args.iter()
                .map(|a| {
                    let extra = if matches!(a, Value::Object(_)) {
                        format!(" {}", describe_trace_value(a, 3))
                    } else {
                        String::new()
                    };
                    format!(
                        "{}:{}{}",
                        a.kind(),
                        a.text().chars().take(40).collect::<String>(),
                        extra
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        if watch_call {
            eprintln!(
                "call trace: entering {label} args={arg_summary:?} stack={:?}",
                self.call_stack
                    .iter()
                    .rev()
                    .take(12)
                    .collect::<Vec<_>>()
            );
        }
        let result = self.call_inner(document, callee, this, args, construct);
        if watch_call {
            match &result {
                Ok(value) => eprintln!(
                    "call trace: leaving {label} -> {}:{:?}",
                    value.kind(),
                    value.text().chars().take(60).collect::<String>()
                ),
                Err(error) => eprintln!("call trace: leaving {label} -> error {error:?}"),
            }
        }
        if str_trace
            && let Ok(value) = &result
            && matches!(value, Value::String(_))
            && value.text() == "[object Object]"
        {
            eprintln!("str trace: callee={label} args={arg_summary:?}");
        }
        if let Ok(value) = &result {
            if matches!(
                label.as_str(),
                "Error" | "TypeError" | "RangeError" | "ReferenceError" | "SyntaxError"
            ) {
                value.put_hidden(
                    "\0error_stack",
                    Value::array(
                        self.call_stack
                            .iter()
                            .rev()
                            .take(64)
                            .map(Value::string)
                            .collect(),
                    ),
                );
            }
        }
        self.call_stack.pop();
        result.map_err(|mut error| {
            if error.stack.len() < 64 {
                error
                    .stack
                    .push(if label == "undefined" || label.is_empty() {
                        String::from("<anonymous>")
                    } else {
                        label
                    });
            }
            error
        })
    }

    fn call_inner(
        &mut self,
        document: &mut BaseDocument,
        callee: Value,
        this: Value,
        args: Vec<Value>,
        construct: bool,
    ) -> Result<Value> {
        let _scope = value::HeapScope::enter(&self.heap);
        self.tick()?;
        if let Some(value) =
            self.proxy_apply(document, &callee, this.clone(), args.clone(), construct)?
        {
            return Ok(value);
        }
        if callee.get("__native").text() == "Function.bound" {
            let target = callee.get("__bound_target");
            let mut arguments = callee.get("__bound_args").items();
            arguments.extend(args);
            return self.call(
                document,
                target,
                callee.get("__bound_this"),
                arguments,
                construct,
            );
        }
        let function = callee
            .as_object()
            .and_then(|object| object.borrow().function.clone());
        if let Some(function) = function {
            if callee
                .as_object()
                .and_then(|object| object.borrow().realm)
                .is_some_and(|realm| realm != self.scope_id)
            {
                return Err(Error::new(
                    "InvalidStateError",
                    "function belongs to another realm",
                ));
            }
            let this = if construct {
                let instance = Value::object("Object");
                if let Some(object) = instance.as_object() {
                    let prototype = callee.get("prototype");
                    if matches!(prototype, Value::Object(_)) {
                        object.borrow_mut().prototype = Some(prototype);
                    }
                }
                instance
            } else {
                this
            };
            return self.call_function(document, function, this, args, construct);
        }
        let name = callee.get("__native");
        if matches!(name, Value::String(_)) {
            let name = name.text();
            if let Some(level) = name.strip_prefix("Console.") {
                self.record_console(
                    level,
                    args.iter().map(Value::text).collect::<Vec<_>>().join(" "),
                );
                return Ok(Value::Undefined);
            }
            if name == "Guest.queueMicrotask" {
                let callback = args.first().cloned().unwrap_or(Value::Undefined);
                if !matches!(
                    callback.kind().as_str(),
                    "Function" | "Native" | "BoundFunction"
                ) {
                    return Err(Error::type_error("microtask callback must be callable"));
                }
                self.queue(callback, self.global.clone(), Vec::new());
                return Ok(Value::Undefined);
            }
            if name == "Guest.deliverMessagePort" && callee.kind() == "Native" {
                self.deliver_message_port(document, this)?;
                return Ok(Value::Undefined);
            }
            if name == "Guest.deliverWindowMessage" && callee.kind() == "Native" {
                let data = args.first().cloned().unwrap_or(Value::Undefined);
                let ports = args
                    .get(1)
                    .cloned()
                    .unwrap_or_else(|| Value::array(Vec::new()));
                let event = Value::object("MessageEvent");
                event.put("type", Value::string("message"));
                event.put("data", data);
                event.put("ports", ports);
                let origin = self
                    .global
                    .get("location")
                    .get("origin")
                    .text();
                event.put("origin", Value::string(if origin.is_empty() { "" } else { &origin }));
                event.put("source", self.global.clone());
                self.dispatch_event(document, self.global.clone(), event)?;
                return Ok(Value::Undefined);
            }
            if name == "IPC.postMessage" {
                let Some(Value::String(message)) = args.first() else {
                    return Err(Error::type_error("IPC message must be a string"));
                };
                let handler = self
                    .ipc_handler
                    .as_ref()
                    .ok_or_else(|| Error::new("InvalidStateError", "IPC is not attached"))?;
                handler(String::from_utf16_lossy(message));
                return Ok(Value::Undefined);
            }
            if let Some(intrinsic) = self.intrinsics.get(&name).copied() {
                return intrinsic(self, &args);
            }
            if let Some(value) =
                self.bridge
                    .call(document, &name, this.clone(), args.clone(), construct)?
            {
                return Ok(value);
            }
            if let Some(value) =
                self.dom_call(document, &name, this.clone(), args.clone(), construct)?
            {
                return Ok(value);
            }
            if let Some(value) =
                self.web_call(document, &name, this.clone(), args.clone(), construct)?
            {
                return Ok(value);
            }
            if let Some(value) =
                self.events_call(document, &name, this.clone(), args.clone(), construct)?
            {
                return Ok(value);
            }
            if let Some(value) = self.regexp_call(document, &name, this.clone(), args.clone())? {
                return Ok(value);
            }
            if let Some(value) =
                date::date_call(self, &name, this.clone(), args.clone(), construct)?
            {
                return Ok(value);
            }
            if let Some(value) = self.weak_call(&name, this.clone(), args.clone())? {
                return Ok(value);
            }
            if let Some(value) = self.builtin_call(document, &name, this, args, construct)? {
                return Ok(value);
            }
            return Err(Error::type_error(format!(
                "native operation {name} is not admitted"
            )));
        }
        Err(Error::type_error(format!(
            "{} is not callable",
            callee.text()
        )))
    }
    pub fn report_error(&mut self, error: Error) {
        if std::env::var_os("CHUZZ_TRACE_ERRORS").is_some() {
            eprintln!(
                "guest error: {}: {} | stack={}",
                error.name,
                error.message,
                error.stack.join(" <- ")
            );
        }
        let sequence = self.errors.last().map_or(1, |entry| entry.sequence + 1);
        self.errors.push(DiagnosticEntry {
            sequence,
            order: sequence,
            level: "error".into(),
            message: format!("{}: {}", error.name, error.message),
            stack: error.stack.join("\n"),
        });
        if self.errors.len() > 1024 {
            self.errors.remove(0);
        }
    }
    pub fn record_console(&mut self, level: &str, message: String) {
        let sequence = self.console.last().map_or(1, |entry| entry.sequence + 1);
        self.console.push(DiagnosticEntry {
            sequence,
            order: sequence,
            level: level.into(),
            message,
            stack: String::new(),
        });
        if self.console.len() > 1024 {
            self.console.remove(0);
        }
    }
}

impl<B: RuntimeBridge> Drop for Guest<B> {
    fn drop(&mut self) {
        self.bridge.teardown();
        self.jobs.clear();
        self.microtasks.clear();
        self.callbacks.clear();
        self.nodes.clear();
        self.heap.borrow_mut().release();
    }
}

#[cfg(test)]
mod tests {
    use super::parse_step_budget;

    #[test]
    fn parse_step_budget_defaults_to_64m() {
        assert_eq!(parse_step_budget(None), 64_000_000);
        assert_eq!(parse_step_budget(Some("not-a-number")), 64_000_000);
        assert_eq!(parse_step_budget(Some("0")), 64_000_000);
    }

    #[test]
    fn parse_step_budget_accepts_positive_override() {
        assert_eq!(parse_step_budget(Some("12345")), 12345);
    }

    #[test]
    fn promise_reactions_run_before_macrotask_jobs() {
        use super::{Guest, HostJob, RuntimeBridge, Value};
        struct NoopBridge;
        impl RuntimeBridge for NoopBridge {}

        let mut document = blitz_html::HtmlDocument::from_html(
            "",
            blitz_dom::DocumentConfig::default(),
        )
        .into();
        let mut guest = Guest::new(NoopBridge);
        guest.evaluate(&mut document, "var order = [];").unwrap();
        let macro_fn = guest
            .evaluate(&mut document, "(function(){ order.push('macro'); })")
            .unwrap();
        let micro_fn = guest
            .evaluate(&mut document, "(function(){ order.push('micro'); })")
            .unwrap();
        guest.jobs.push_back(HostJob {
            callback: macro_fn,
            this: Value::Undefined,
            args: Vec::new(),
        });
        guest.microtasks.push_back(HostJob {
            callback: micro_fn,
            this: Value::Undefined,
            args: Vec::new(),
        });
        assert!(!guest.drain_jobs(&mut document, 8).unwrap());
        let result = guest.evaluate(&mut document, "order.join(',')").unwrap();
        assert_eq!(result.text(), "micro,macro");
    }

    #[test]
    fn promise_then_enqueues_a_microtask() {
        use super::{Guest, RuntimeBridge};
        struct NoopBridge;
        impl RuntimeBridge for NoopBridge {}

        let mut document = blitz_html::HtmlDocument::from_html(
            "",
            blitz_dom::DocumentConfig::default(),
        )
        .into();
        let mut guest = Guest::new(NoopBridge);
        guest
            .evaluate(
                &mut document,
                "var order = []; Promise.resolve().then(function(){ order.push('p'); });",
            )
            .unwrap();
        assert_eq!(guest.jobs.len(), 0);
        assert_eq!(guest.microtasks.len(), 1);
        assert!(!guest.drain_jobs(&mut document, 8).unwrap());
        let result = guest.evaluate(&mut document, "order.join(',')").unwrap();
        assert_eq!(result.text(), "p");
    }
}
