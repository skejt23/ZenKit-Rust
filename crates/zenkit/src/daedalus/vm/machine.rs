// Copyright (c) 2026 skejt23 (ZenKit Rust port)
// Copyright (c) 2021-2024 GothicKit Contributors.
// SPDX-License-Identifier: MIT
use super::*;

pub(super) enum StackValue {
    Value(Value),
    Reference(Reference),
}
impl StackValue {
    #[inline]
    pub fn bytes(&self) -> usize {
        match self {
            Self::Value(v) => v.bytes_len(),
            Self::Reference(_) => 0,
        }
    }
}
pub(super) struct Frame {
    pub trace: FrameTrace,
    pub result: DataType,
    /// The function's variables belong to each call of it.
    pub own_variables: bool,
    /// The variables an earlier running call of the function had, restored on return.
    pub locals: Vec<(SymbolId, Vec<Value>)>,
    pub local_cells: usize,
    pub local_bytes: usize,
    /// Instruction position expected at `trace.return_pc`; checked before use.
    pub return_ip: usize,
}
pub(super) struct Binding {
    pub symbol: SymbolId,
    pub key: u32,
    pub parameters: Arc<[Parameter]>,
    pub result: DataType,
    pub raw: bool,
    /// A raw override whose callback may hand the call back to the bytecode.
    pub fallthrough: bool,
}
/// The bindings of externals, by symbol index, or of overrides, by address. The sorted
/// keys lie apart from the bindings, so a lookup touches little memory.
#[derive(Default)]
pub(super) struct Bindings {
    keys: Vec<u32>,
    list: Vec<Binding>,
}
impl Bindings {
    #[inline]
    pub fn find(&self, key: u32) -> Option<&Binding> {
        self.keys.binary_search(&key).ok().map(|i| &self.list[i])
    }
    fn put(&mut self, key: u32, binding: Binding) -> Result<()> {
        match self.keys.binary_search(&key) {
            Ok(i) => self.list[i] = binding,
            Err(i) => {
                reserve(&mut self.keys, 1)?;
                reserve(&mut self.list, 1)?;
                self.keys.insert(i, key);
                self.list.insert(i, binding);
            }
        }
        Ok(())
    }
}
#[derive(Clone, Copy)]
pub(super) enum DefaultBinding {
    Error,
    Zero(Option<u32>),
    Raw(u32),
}

/// An executing machine owns its mutable state and shares its checked code index
/// (machines over one Script may share one) while borrowing immutable Script storage.
/// It does not own or borrow Host between calls.
pub struct Vm<'s> {
    pub(super) code: Arc<Executable<'s>>,
    pub(super) state: RuntimeState<'s>,
    pub(super) policy: Policy,
    pub(super) stack: Vec<StackValue>,
    pub(super) frames: Vec<Frame>,
    pub(super) externals: Bindings,
    pub(super) overrides: Bindings,
    pub(super) default: DefaultBinding,
    pub(super) pc: u32,
    /// Instruction position expected at `pc`. Only a hint: every fetch checks
    /// it against `pc` and searches the index when they disagree.
    pub(super) ip: usize,
    pub(super) context: Option<InstanceId>,
    pub(super) temporary_bytes: usize,
    pub(super) snapshot_cells: usize,
    pub(super) fuel: u64,
    pub(super) host_depth: usize,
    pub(super) invocations: usize,
    pub(super) terminal: Option<FaultKind>,
    /// Fetches whose position hint was stale and needed a search.
    #[cfg(test)]
    pub(super) position_searches: usize,
    /// Emptied callback argument buffers, one per callback nesting level
    /// reached so far, reused so a callback costs no allocation.
    pub(super) argument_buffers: Vec<Vec<Argument>>,
    /// Integer pops accept an instance as the index of its bound symbol.
    pub(super) instance_ints: bool,
}
impl fmt::Debug for Vm<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vm")
            .field("pc", &self.pc)
            .field("stack", &self.stack.len())
            .field("frames", &self.frames.len())
            .field("state", &self.state)
            .finish()
    }
}
impl<'s> Vm<'s> {
    /// `code` is an [`Executable`] or an `Arc` of one shared with other machines.
    /// Build a shareable index with [`Script::validate_runtime_code`], which, like
    /// [`Vm::from_script`], defers PUSHVV bounds to execution so each machine can
    /// [`Vm::grow`] its own arrays. [`Script::validate_code`] rejects such bytecode.
    pub fn new(
        code: impl Into<Arc<Executable<'s>>>,
        policy: Policy,
        limits: Limits,
    ) -> Result<Self> {
        let code = code.into();
        let state = RuntimeState::new(code.script(), limits)?;
        Self::with_state(code, state, policy)
    }
    /// Runtime-aware validation retains all opcode/role/branch checks, while
    /// PUSHVV extents are checked at execution against possibly grown arrays.
    pub fn from_script(
        script: &'s Script,
        decode: DecodeLimits,
        policy: Policy,
        limits: Limits,
    ) -> Result<Self> {
        Self::new(script.validate_runtime_code(decode)?, policy, limits)
    }
    pub fn with_state(
        code: impl Into<Arc<Executable<'s>>>,
        state: RuntimeState<'s>,
        policy: Policy,
    ) -> Result<Self> {
        let code = code.into();
        if !std::ptr::eq(code.script(), state.script) {
            return Err(fault(FaultKind::InvalidHandle));
        }
        Ok(Self {
            code,
            state,
            policy,
            stack: Vec::new(),
            frames: Vec::new(),
            externals: Bindings::default(),
            overrides: Bindings::default(),
            default: DefaultBinding::Error,
            pc: 0,
            ip: 0,
            context: None,
            temporary_bytes: 0,
            snapshot_cells: 0,
            fuel: 0,
            host_depth: 0,
            invocations: 0,
            terminal: None,
            #[cfg(test)]
            position_searches: 0,
            argument_buffers: Vec::new(),
            instance_ints: false,
        })
    }
    pub fn into_state(self) -> RuntimeState<'s> {
        self.state
    }
    #[inline]
    pub fn state(&self) -> &RuntimeState<'s> {
        &self.state
    }
    #[inline]
    pub fn script(&self) -> &'s Script {
        self.code.script()
    }
    /// The checked code index this machine executes, for decoding instructions
    /// (for example scanning a function's body) without building another index.
    #[inline]
    pub fn code(&self) -> &Executable<'s> {
        &self.code
    }
    pub fn policy(&self) -> Policy {
        self.policy
    }
    pub fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
    }
    /// Off by default. When on, an integer pop that meets an instance (a value,
    /// or a reference to an instance variable) yields the index of the symbol
    /// the instance is bound to, and zero for a null or unbound instance, instead
    /// of failing with [`FaultKind::WrongType`]. This covers the integer
    /// parameters of script functions and externals called by the script, integer
    /// stores and integer results. The arguments of [`Self::call`] are not popped
    /// and must still match the declared types. The setting belongs to the machine,
    /// not to its [`RuntimeState`].
    pub fn set_int_pops_accept_instances(&mut self, enabled: bool) {
        self.instance_ints = enabled;
    }
    pub fn pc(&self) -> u32 {
        self.pc
    }
    pub fn fuel_remaining(&self) -> u64 {
        self.fuel
    }
    pub fn stack_len(&self) -> usize {
        self.stack.len()
    }
    pub fn call_depth(&self) -> usize {
        self.frames.len()
    }
    pub fn trace(&self) -> impl DoubleEndedIterator<Item = FrameTrace> + ExactSizeIterator + '_ {
        self.frames.iter().map(|f| f.trace)
    }
    /// All retained stack entries, oldest first, including callers' entries.
    #[inline]
    pub fn stack(
        &self,
    ) -> impl DoubleEndedIterator<Item = StackEntry<'_>> + ExactSizeIterator + '_ {
        self.stack.iter().map(|v| match v {
            StackValue::Value(v) => StackEntry::Value(v),
            StackValue::Reference(r) => StackEntry::Reference(*r),
        })
    }
    #[inline]
    pub fn current_instance(&self) -> Option<InstanceId> {
        self.context
    }
    pub fn set_current_instance(&mut self, instance: Option<InstanceId>) -> Result<()> {
        if let Some(i) = instance {
            self.state.instance(i)?;
        }
        self.context = instance;
        Ok(())
    }
    pub fn global(&self, name: &[u8]) -> Option<SymbolId> {
        self.script().find_name(name).map(|s| s.id())
    }
    pub fn global_self(&self) -> Option<SymbolId> {
        self.global(b"SELF")
    }
    pub fn global_other(&self) -> Option<SymbolId> {
        self.global(b"OTHER")
    }
    pub fn global_victim(&self) -> Option<SymbolId> {
        self.global(b"VICTIM")
    }
    pub fn global_hero(&self) -> Option<SymbolId> {
        self.global(b"HERO")
    }
    pub fn global_item(&self) -> Option<SymbolId> {
        self.global(b"ITEM")
    }
    #[inline]
    pub(super) fn note<T>(&mut self, result: Result<T>) -> Result<T> {
        result.map_err(|e| self.noted(e))
    }
    #[cold]
    #[inline(never)]
    fn noted(&mut self, e: Fault) -> Fault {
        if e.is_terminal() && (self.invocations != 0 || self.host_depth != 0) {
            self.terminal = Some(e.kind);
        }
        e
    }
    #[inline]
    pub(super) fn free_strings(&self) -> usize {
        self.state
            .limits
            .string_bytes
            .saturating_sub(self.state.bytes)
            .saturating_sub(self.temporary_bytes)
    }
    pub fn register_class(&mut self, class: SymbolId, specs: &[MemberSpec<'_>]) -> Result<ClassId> {
        self.class_edit(|state| state.register_class(class, specs))
    }
    pub fn register_classes(&mut self, classes: &[ClassRegistration<'_>]) -> Result<Vec<ClassId>> {
        self.class_edit(|state| state.register_classes(classes))
    }
    pub fn register_opaque(&mut self, class: SymbolId) -> Result<ClassId> {
        self.class_edit(|state| state.register_opaque(class))
    }
    fn class_edit<T>(
        &mut self,
        edit: impl FnOnce(&mut RuntimeState<'s>) -> Result<T>,
    ) -> Result<T> {
        // Registration has no callbacks; restore the full policy before exposing state.
        let limit = self.state.limits.bindings;
        self.state.limits.bindings = limit.saturating_sub(self.function_binding_count());
        let result = edit(&mut self.state);
        self.state.limits.bindings = limit;
        self.note(result)
    }
    fn function_binding_count(&self) -> usize {
        (self.externals.list.iter())
            .chain(&self.overrides.list)
            .map(|v| 1 + v.parameters.len())
            .sum()
    }
    pub fn allocate_host(
        &mut self,
        symbol: SymbolId,
        class: ClassId,
        key: HostKey,
    ) -> Result<InstanceId> {
        let r = self.state.allocate_host(symbol, class, key);
        self.note(r)
    }
    pub fn allocate_opaque(&mut self, symbol: SymbolId, class: ClassId) -> Result<InstanceId> {
        let r = self.state.allocate_opaque(symbol, class);
        self.note(r)
    }
    pub fn allocate_transient(&mut self, key: HostKey) -> Result<InstanceId> {
        let r = self.state.allocate_transient(key);
        self.note(r)
    }
    /// See [`RuntimeState::intern_transient`].
    pub fn intern_transient(&mut self, key: HostKey) -> Result<InstanceId> {
        let r = self.state.intern_transient(key);
        self.note(r)
    }
    pub fn bind_instance(&mut self, id: InstanceId, symbol: SymbolId) -> Result<()> {
        let r = self.state.bind_instance(id, symbol);
        self.note(r)
    }
    pub fn grow(&mut self, symbol: SymbolId, n: usize) -> Result<()> {
        let r = self.state.grow(symbol, n);
        self.note(r)
    }
    pub fn set_access_trap(&mut self, symbol: SymbolId, enabled: bool) -> Result<()> {
        self.state.set_access_trap(symbol, enabled)
    }
    /// Off by default. When on, the parameters and locals of the function `symbol`
    /// belong to each call of it: a recursive call restores them on return, and a
    /// result that names one of them is returned as the value it held when the
    /// call returned. Such a result is no variable, so the caller cannot take it
    /// as an assignment target or an instance reference: that fails with
    /// [`FaultKind::WrongType`], and a write to a returned string is discarded,
    /// like any write to a temporary string.
    pub fn set_recursive_locals(&mut self, symbol: SymbolId, enabled: bool) -> Result<()> {
        self.state.set_recursive_locals(symbol, enabled)
    }
    #[inline]
    pub fn set_global(&mut self, symbol: SymbolId, index: usize, value: Value) -> Result<()> {
        let old = self.state.global(symbol, index)?.bytes_len();
        let r = checked(
            self.state.bytes + self.temporary_bytes - old,
            value.bytes_len(),
            self.state.limits.string_bytes,
            LimitKind::Strings,
        );
        self.note(r)?;
        let r = self.state.set_global(symbol, index, value);
        self.note(r)
    }
    /// Explicit host edit of opaque storage, independent of script CONST policy.
    pub fn set_opaque_member(
        &mut self,
        id: InstanceId,
        symbol: SymbolId,
        index: usize,
        value: Value,
    ) -> Result<()> {
        let old = self.state.opaque_member(id, symbol, index)?.bytes_len();
        let rr = checked(
            self.state.bytes + self.temporary_bytes - old,
            value.bytes_len(),
            self.state.limits.string_bytes,
            LimitKind::Strings,
        );
        self.note(rr)?;
        let rr = self.state.set_opaque_member(id, symbol, index, value);
        self.note(rr)
    }
    #[inline]
    pub fn reference(
        &self,
        symbol: SymbolId,
        index: usize,
        context: Option<InstanceId>,
    ) -> Result<Reference> {
        self.script().get(symbol)?;
        if let Some(i) = context {
            self.state.instance(i)?;
        }
        Ok(Reference {
            symbol,
            index,
            context,
        })
    }
    pub fn push_reference(&mut self, symbol: SymbolId, index: usize) -> Result<()> {
        let r = self.reference(symbol, index, self.context)?;
        self.push_ref(r)
    }
    #[inline]
    pub fn push_ref(&mut self, r: Reference) -> Result<()> {
        self.reference(r.symbol, r.index, r.context)?;
        self.push_stack(StackValue::Reference(r))
    }
    #[inline]
    pub fn push(&mut self, value: Value) -> Result<()> {
        self.state.check_value(&value)?;
        self.push_stack(StackValue::Value(value))
    }
    pub fn push_string(&mut self, bytes: &[u8]) -> Result<()> {
        let r = Value::bytes(bytes, self.free_strings());
        let v = self.note(r)?;
        self.push(v)
    }
    #[inline]
    pub(super) fn push_stack(&mut self, value: StackValue) -> Result<()> {
        // Within the stack and string limits and capacity, the checks below pass.
        let bytes = value.bytes();
        if self.stack.len() < self.state.limits.stack
            && self.stack.len() < self.stack.capacity()
            && (self.state.bytes + self.temporary_bytes)
                .checked_add(bytes)
                .is_some_and(|n| n <= self.state.limits.string_bytes)
        {
            self.temporary_bytes += bytes;
            self.stack.push(value);
            return Ok(());
        }
        self.push_stack_checked(value)
    }
    #[cold]
    #[inline(never)]
    fn push_stack_checked(&mut self, value: StackValue) -> Result<()> {
        let r = checked(
            self.stack.len(),
            1,
            self.state.limits.stack,
            LimitKind::Stack,
        );
        self.note(r)?;
        let r = checked(
            self.state.bytes + self.temporary_bytes,
            value.bytes(),
            self.state.limits.string_bytes,
            LimitKind::Strings,
        );
        self.note(r)?;
        let r = reserve(&mut self.stack, 1);
        self.note(r)?;
        self.temporary_bytes += value.bytes();
        self.stack.push(value);
        Ok(())
    }
    pub fn top_is_reference(&self) -> Result<bool> {
        if self.stack_empty() {
            return Err(fault(FaultKind::StackUnderflow));
        }
        Ok(matches!(
            self.stack.last().unwrap(),
            StackValue::Reference(_) | StackValue::Value(Value::Bytes(_))
        ))
    }
    #[inline]
    pub fn pop_reference(&mut self) -> Result<StackReference> {
        match self.pop_stack()? {
            StackValue::Reference(r) => Ok(StackReference::Symbol(r)),
            StackValue::Value(Value::Bytes(v)) => Ok(StackReference::Temporary(v)),
            StackValue::Value(v) => Err(fault(FaultKind::WrongType).types(
                FaultOperation::StackPop,
                ExpectedType::Reference,
                GivenType::Value(v.data_type()),
            )),
        }
    }
    pub fn push_stack_reference(&mut self, r: StackReference) -> Result<()> {
        match r {
            StackReference::Symbol(r) => self.push_ref(r),
            StackReference::Temporary(v) => self.push(Value::Bytes(v)),
        }
    }
    #[inline]
    pub(super) fn stack_empty(&self) -> bool {
        self.stack.len() <= self.frames.last().map_or(0, |f| f.trace.stack_base)
    }
    #[inline]
    pub(super) fn argument_base(&self, count: usize) -> Result<usize> {
        let floor = self.frames.last().map_or(0, |f| f.trace.stack_base);
        let base = self
            .stack
            .len()
            .checked_sub(count)
            .filter(|base| *base >= floor)
            .ok_or_else(|| fault(FaultKind::StackUnderflow))?;
        Ok(base)
    }
    #[inline]
    pub(super) fn pop_stack(&mut self) -> Result<StackValue> {
        if self.stack_empty() {
            return Err(fault(FaultKind::StackUnderflow));
        }
        let v = self.stack.pop().unwrap();
        self.temporary_bytes -= v.bytes();
        Ok(v)
    }
    #[inline]
    pub(super) fn truncate_stack(&mut self, n: usize) {
        while self.stack.len() > n {
            let v = self.stack.pop().unwrap();
            self.temporary_bytes -= v.bytes();
        }
    }
    /// Moves the program counter to the instruction at `pc`. Inside a raw
    /// callback or an access trap the machine still adds the width of the
    /// instruction it runs, so the script goes on that far after `pc`: return
    /// [`HostReturn::Jump`] or [`Trap::Jump`] to continue exactly at a position.
    pub fn jump(&mut self, pc: u32) -> Result<()> {
        let Some(ip) = self.code.decoded().index_of(pc) else {
            return Err(
                fault(FaultKind::CodeBoundary).with_detail(FaultDetail::Address { requested: pc })
            );
        };
        self.pc = pc;
        self.ip = ip;
        Ok(())
    }
    /// The existing global element `index` of a reference's nonmember symbol;
    /// `None` where [`RuntimeState::global`] would fault. The fast paths below
    /// resolve stacked references only through this.
    #[inline]
    pub(super) fn stacked_global(&self, symbol: SymbolId, index: usize) -> Option<&Value> {
        let s = self.script().get(symbol).ok()?;
        if s.is_member() {
            return None;
        }
        self.state.slots[s.index() as usize].values.get(index)
    }
    /// The top entry when it is a scalar value or a reference to an existing
    /// scalar global element: exactly the entries a pop resolves without
    /// faults, host calls or string copies.
    #[inline]
    fn top_scalar(&self) -> Option<&Value> {
        if self.stack_empty() {
            return None;
        }
        let v = match self.stack.last()? {
            StackValue::Value(v) => v,
            StackValue::Reference(r) => self.stacked_global(r.symbol, r.index)?,
        };
        (!matches!(v, Value::Bytes(_))).then_some(v)
    }
    /// The length of the string global element the top entry refers to.
    #[inline]
    pub(super) fn global_string_len(&self) -> Option<usize> {
        if self.stack_empty() {
            return None;
        }
        let StackValue::Reference(r) = self.stack.last()? else {
            return None;
        };
        match self.stacked_global(r.symbol, r.index)? {
            Value::Bytes(b) => Some(b.len()),
            _ => None,
        }
    }
    /// Drops the top entry found by [`Self::top_scalar`] or
    /// [`Self::global_string_len`]; it holds no string bytes.
    #[inline]
    pub(super) fn drop_top_scalar(&mut self) {
        self.stack.pop();
    }
    #[inline]
    pub fn pop_int<H: Host>(&mut self, host: &mut H) -> VmResult<i32, H::Error> {
        if let Some(&(Value::Int(n) | Value::Function(n))) = self.top_scalar() {
            self.drop_top_scalar();
            return Ok(n);
        }
        self.pop_int_resolved(host)
    }
    fn pop_int_resolved<H: Host>(&mut self, host: &mut H) -> VmResult<i32, H::Error> {
        if self.stack_empty() && self.policy.numeric_underflow_zero {
            return Ok(0);
        }
        let (v, symbol) = self.pop_value_with_symbol(host)?;
        if self.instance_ints
            && let Value::Instance(instance) = v
        {
            return Ok(self.instance_symbol_index(instance)?);
        }
        Ok(v.as_int().map_err(|e| e.extracted(symbol))?)
    }
    /// The index of the symbol an instance is bound to; zero for none.
    fn instance_symbol_index(&self, instance: Option<InstanceId>) -> Result<i32> {
        let Some(id) = instance else {
            return Ok(0);
        };
        Ok(self
            .state
            .instance(id)?
            .symbol
            .map_or(0, |s| s.index() as i32))
    }
    #[inline]
    pub fn pop_float<H: Host>(&mut self, host: &mut H) -> VmResult<f32, H::Error> {
        match self.top_scalar() {
            Some(&Value::Float(n)) => {
                self.drop_top_scalar();
                return Ok(n);
            }
            Some(&Value::Int(n)) => {
                self.drop_top_scalar();
                return Ok(f32::from_bits(n as u32));
            }
            _ => {}
        }
        self.pop_float_resolved(host)
    }
    fn pop_float_resolved<H: Host>(&mut self, host: &mut H) -> VmResult<f32, H::Error> {
        if self.stack_empty() && self.policy.numeric_underflow_zero {
            return Ok(0.0);
        }
        let (v, symbol) = self.pop_value_with_symbol(host)?;
        Ok(v.as_float().map_err(|e| e.extracted(symbol))?)
    }
    /// The top entry's instance when it is an instance value or a reference
    /// to a global whose first element is one.
    #[inline]
    fn top_instance(&self) -> Option<Option<InstanceId>> {
        if self.stack_empty() {
            return None;
        }
        let v = match self.stack.last()? {
            StackValue::Value(v) => v,
            // An instance pop reads the first element, whatever the index.
            StackValue::Reference(r) => self.stacked_global(r.symbol, 0)?,
        };
        match v {
            Value::Instance(i) => Some(*i),
            _ => None,
        }
    }
    #[inline]
    pub fn pop_instance<H: Host>(
        &mut self,
        host: &mut H,
    ) -> VmResult<Option<InstanceId>, H::Error> {
        if let Some(i) = self.top_instance() {
            self.drop_top_scalar();
            return Ok(i);
        }
        self.pop_instance_resolved(host)
    }
    fn pop_instance_resolved<H: Host>(
        &mut self,
        _host: &mut H,
    ) -> VmResult<Option<InstanceId>, H::Error> {
        let (v, symbol) = match self.pop_stack()? {
            StackValue::Reference(r) => (
                self.state
                    .global(r.symbol, 0)?
                    .try_copy(self.free_strings())?,
                Some(r.symbol),
            ),
            StackValue::Value(v) => (v, None),
        };
        Ok(v.as_instance().map_err(|e| e.extracted(symbol))?)
    }
    pub fn pop_string<H: Host>(&mut self, host: &mut H) -> VmResult<Vec<u8>, H::Error> {
        let (value, symbol) = self.pop_value_with_symbol(host)?;
        let given = value.data_type();
        match value {
            Value::Bytes(v) => Ok(v),
            _ => Err(fault(FaultKind::WrongType)
                .types(
                    FaultOperation::StackPop,
                    ExpectedType::Exact(DataType::String),
                    GivenType::Value(given),
                )
                .extracted(symbol)
                .into()),
        }
    }
    fn pop_value_with_symbol<H: Host>(
        &mut self,
        host: &mut H,
    ) -> VmResult<(Value, Option<SymbolId>), H::Error> {
        match self.pop_stack()? {
            StackValue::Value(v) => Ok((v, None)),
            StackValue::Reference(r) => self.read_stacked(host, r).map(|v| (v, Some(r.symbol))),
        }
    }
    /// [`Self::read_reference`] for a reference from this VM's stack. Its symbol
    /// and context were checked when it was pushed, and instances are never
    /// removed, so a scalar global element is copied directly.
    #[inline]
    pub(super) fn read_stacked<H: Host>(
        &mut self,
        host: &mut H,
        r: Reference,
    ) -> VmResult<Value, H::Error> {
        if let Some(v) = self.stacked_global(r.symbol, r.index) {
            match *v {
                Value::Int(n) => return Ok(Value::Int(n)),
                Value::Float(n) => return Ok(Value::Float(n)),
                Value::Instance(n) => return Ok(Value::Instance(n)),
                Value::Function(n) => return Ok(Value::Function(n)),
                Value::Bytes(_) => {}
            }
        }
        self.read_reference(host, r)
    }
    pub fn read_reference<H: Host>(
        &mut self,
        host: &mut H,
        r: Reference,
    ) -> VmResult<Value, H::Error> {
        self.reference(r.symbol, r.index, r.context)?;
        let s = self.script().get(r.symbol).map_err(Fault::from)?;
        if !s.is_member() {
            let v = self
                .state
                .global(r.symbol, r.index)?
                .try_copy(self.free_strings());
            return Ok(self.note(v)?);
        }
        let Some(id) = r.context else {
            if self.policy.allow_null_members {
                return Ok(default_value(s.data_type())?);
            }
            return Err(fault(FaultKind::NoContext)
                .at(r.symbol)
                .with_detail(FaultDetail::Access {
                    operation: FaultOperation::ReferenceRead,
                })
                .into());
        };
        if !matches!(
            s.data_type(),
            DataType::Int | DataType::Function | DataType::Float | DataType::String
        ) {
            return Err(fault(FaultKind::WrongType)
                .at(r.symbol)
                .types(
                    FaultOperation::ReferenceRead,
                    ExpectedType::ScalarMember,
                    GivenType::Symbol(s.into()),
                )
                .into());
        }
        let backend = self.state.instance(id)?.backend;
        if r.index >= usize::from(s.count()) {
            return Err(fault(FaultKind::Index)
                .at(r.symbol)
                .element(r.index)
                .with_detail(FaultDetail::Index {
                    operation: FaultOperation::ReferenceRead,
                    length: usize::from(s.count()),
                })
                .into());
        }
        let v = match backend {
            InstanceBackend::Opaque => {
                let v = self
                    .state
                    .opaque_member(id, r.symbol, r.index)?
                    .try_copy(self.free_strings());
                self.note(v)?
            }
            InstanceBackend::Host(key) => {
                let m = self.state.resolve_member(id, r.symbol, r.index)?;
                self.host(host, |h, cx| h.get_member(cx, key, m, r.index))?
            }
            InstanceBackend::Transient(key) => {
                self.host(host, |h, cx| h.get_transient(cx, key, r.symbol, r.index))?
            }
        };
        if !value_matches(&v, s.data_type()) {
            return Err(fault(FaultKind::WrongType)
                .at(r.symbol)
                .types(
                    FaultOperation::ReferenceRead,
                    ExpectedType::Storage(s.data_type()),
                    GivenType::Value(v.data_type()),
                )
                .into());
        }
        self.state.check_value(&v)?;
        let rr = checked(0, v.bytes_len(), self.free_strings(), LimitKind::Strings);
        self.note(rr)?;
        Ok(v)
    }
    /// [`Self::write_reference`] for a reference from this VM's stack (see
    /// [`Self::read_stacked`]). A scalar store to a writable scalar global
    /// element changes no string accounting, so it is stored directly once the
    /// accounting check of [`Self::set_global`] is known to pass.
    #[inline]
    pub(super) fn write_stacked<H: Host>(
        &mut self,
        host: &mut H,
        r: Reference,
        v: Value,
    ) -> VmResult<(), H::Error> {
        let within = self.state.bytes + self.temporary_bytes <= self.state.limits.string_bytes;
        if within
            && !matches!(v, Value::Bytes(_) | Value::Instance(Some(_)))
            && let Ok(s) = self.script().get(r.symbol)
            && !s.is_member()
            && (!s.is_const() || self.policy.ignore_const)
            && value_matches(&v, s.data_type())
            && self.state.slots[s.index() as usize]
                .values
                .get(r.index)
                .is_some_and(|slot| !matches!(slot, Value::Bytes(_)))
            && let Ok(values) = self.state.own(s.index() as usize)
        {
            values[r.index] = v;
            return Ok(());
        }
        self.write_reference(host, r, v)
    }
    pub fn write_reference<H: Host>(
        &mut self,
        host: &mut H,
        r: Reference,
        v: Value,
    ) -> VmResult<(), H::Error> {
        self.reference(r.symbol, r.index, r.context)?;
        let s = self.script().get(r.symbol).map_err(Fault::from)?;
        if s.is_const() && !self.policy.ignore_const {
            return Err(fault(FaultKind::Constant)
                .at(r.symbol)
                .with_detail(FaultDetail::Access {
                    operation: FaultOperation::ReferenceWrite,
                })
                .into());
        }
        if !value_matches(&v, s.data_type()) {
            return Err(fault(FaultKind::WrongType)
                .at(r.symbol)
                .types(
                    FaultOperation::ReferenceWrite,
                    ExpectedType::Storage(s.data_type()),
                    GivenType::Value(v.data_type()),
                )
                .into());
        }
        self.state.check_value(&v)?;
        if !s.is_member() {
            return Ok(self.set_global(r.symbol, r.index, v)?);
        }
        let Some(id) = r.context else {
            if self.policy.allow_null_members {
                return Ok(());
            }
            return Err(fault(FaultKind::NoContext)
                .at(r.symbol)
                .with_detail(FaultDetail::Access {
                    operation: FaultOperation::ReferenceWrite,
                })
                .into());
        };
        if r.index >= usize::from(s.count()) {
            return Err(fault(FaultKind::Index)
                .at(r.symbol)
                .element(r.index)
                .with_detail(FaultDetail::Index {
                    operation: FaultOperation::ReferenceWrite,
                    length: usize::from(s.count()),
                })
                .into());
        }
        if !matches!(
            s.data_type(),
            DataType::Int | DataType::Function | DataType::Float | DataType::String
        ) {
            return Err(fault(FaultKind::WrongType)
                .at(r.symbol)
                .types(
                    FaultOperation::ReferenceWrite,
                    ExpectedType::ScalarMember,
                    GivenType::Symbol(s.into()),
                )
                .into());
        }
        match self.state.instance(id)?.backend {
            InstanceBackend::Opaque => {
                let old = self.state.opaque_member(id, r.symbol, r.index)?.bytes_len();
                let rr = checked(
                    self.state.bytes + self.temporary_bytes - old,
                    v.bytes_len(),
                    self.state.limits.string_bytes,
                    LimitKind::Strings,
                );
                self.note(rr)?;
                let rr = self.state.set_opaque_member(id, r.symbol, r.index, v);
                self.note(rr)?;
                Ok(())
            }
            InstanceBackend::Host(key) => {
                let m = self.state.resolve_member(id, r.symbol, r.index)?;
                self.host_value(host, v, |h, cx, v| h.set_member(cx, key, m, r.index, v))
            }
            InstanceBackend::Transient(key) => self.host_value(host, v, |h, cx, v| {
                h.set_transient(cx, key, r.symbol, r.index, v)
            }),
        }
    }
    fn host_value<H: Host, T>(
        &mut self,
        host: &mut H,
        value: Value,
        call: impl FnOnce(&mut H, &mut HostContext<'_, 's>, Value) -> VmResult<T, H::Error>,
    ) -> VmResult<T, H::Error> {
        let bytes = value.bytes_len();
        let rr = checked(0, bytes, self.free_strings(), LimitKind::Strings);
        self.note(rr)?;
        self.temporary_bytes += bytes;
        let result = self.host(host, |h, cx| call(h, cx, value));
        self.temporary_bytes -= bytes;
        result
    }
    pub(super) fn host<H: Host, T>(
        &mut self,
        host: &mut H,
        call: impl FnOnce(&mut H, &mut HostContext<'_, 's>) -> VmResult<T, H::Error>,
    ) -> VmResult<T, H::Error> {
        if self.invocations == 0 && self.host_depth == 0 {
            self.terminal = None;
            self.fuel = self.state.limits.fuel;
        }
        let rr = checked(
            self.host_depth,
            1,
            self.state.limits.host_depth,
            LimitKind::HostDepth,
        );
        self.note(rr)?;
        self.host_depth += 1;
        let result = call(host, &mut HostContext { vm: self });
        self.host_depth -= 1;
        match result {
            Ok(value) => match self.terminal {
                None => Ok(value),
                Some(kind) => Err(fault(kind).into()),
            },
            Err(e) => Err(self.host_failed(e)),
        }
    }
    #[cold]
    #[inline(never)]
    fn host_failed<E>(&mut self, e: VmError<E>) -> VmError<E> {
        match self.terminal {
            Some(kind) if e.fault.kind != kind => return fault(kind).into(),
            Some(_) => {}
            None if e.fault.is_terminal() => self.terminal = Some(e.fault.kind),
            None => {}
        }
        e
    }
    pub(super) fn result_type(&self, s: SymbolRef<'_>) -> Result<DataType> {
        if s.has_return() {
            if s.data_type() != DataType::Function {
                return Err(fault(FaultKind::Signature).at(s.id()).types(
                    FaultOperation::Return,
                    ExpectedType::TopLevelFunction,
                    GivenType::Symbol(s.into()),
                ));
            }
            let t = s.return_type()?;
            if matches!(
                t,
                DataType::Void | DataType::Class | DataType::Prototype | DataType::Unknown(_)
            ) {
                return Err(fault(FaultKind::Signature).at(s.id()).types(
                    FaultOperation::Return,
                    ExpectedType::ReturnValue,
                    GivenType::Type(t),
                ));
            }
            Ok(t)
        } else {
            Ok(DataType::Void)
        }
    }
    pub(super) fn parameter_count(&self, s: SymbolRef<'_>) -> Result<usize> {
        if s.data_type() == DataType::Function {
            Ok(self.script().parameters(s.id())?.len())
        } else {
            Ok(0)
        }
    }
    fn binding(
        &self,
        symbol: SymbolId,
        key: u32,
        parameters: &[Parameter],
        result: DataType,
        raw: bool,
        over: bool,
    ) -> Result<Binding> {
        let s = self.script().get(symbol)?;
        let operation = if over {
            FaultOperation::OverrideFunction
        } else {
            FaultOperation::RegisterExternal
        };
        if s.is_member()
            || !matches!(
                s.data_type(),
                DataType::Function | DataType::Prototype | DataType::Instance
            )
        {
            return Err(fault(FaultKind::WrongType).at(symbol).types(
                operation,
                ExpectedType::Callable,
                GivenType::Symbol(s.into()),
            ));
        }
        if !raw {
            let expected = self.result_type(s)?;
            if expected != result {
                return Err(fault(FaultKind::Signature).at(symbol).with_detail(
                    FaultDetail::Return {
                        callable: Some(symbol),
                        expected: ReturnExpectation::Type(expected),
                        given: GivenType::Type(result),
                    },
                ));
            }
            let expected = self.parameter_count(s)?;
            if expected != parameters.len() {
                return Err(fault(FaultKind::Signature).at(symbol).with_detail(
                    FaultDetail::Counts {
                        operation,
                        role: CountRole::Arguments,
                        expected,
                        given: parameters.len(),
                    },
                ));
            }
            if s.data_type() == DataType::Function {
                for (position, (p, provided)) in self
                    .script()
                    .parameters(symbol)?
                    .zip(parameters)
                    .enumerate()
                {
                    let matches = match provided {
                        Parameter::InstanceReference => p.data_type() == DataType::Instance,
                        Parameter::Value(t) => {
                            *t == p.data_type()
                                || matches!(
                                    (*t, p.data_type()),
                                    (
                                        DataType::Int | DataType::Function,
                                        DataType::Int | DataType::Function
                                    )
                                )
                        }
                    };
                    if !matches {
                        return Err(fault(FaultKind::Signature).at(p.id()).with_detail(
                            FaultDetail::ParameterType {
                                operation,
                                callable: symbol,
                                position,
                                expected: p.data_type(),
                                given: GivenType::Parameter(*provided),
                            },
                        ));
                    }
                }
            }
        }
        let address = s.address().ok_or_else(|| fault(FaultKind::CodeBoundary))? as u32;
        let old = if over {
            self.overrides.find(address)
        } else {
            self.externals.find(symbol.index())
        }
        .map_or(0, |b| 1 + b.parameters.len());
        let total = self.state.binding_count() + self.function_binding_count() - old;
        checked(total, 1, self.state.limits.bindings, LimitKind::Bindings)?;
        checked(
            total + 1,
            parameters.len(),
            self.state.limits.bindings,
            LimitKind::Bindings,
        )?;
        let mut owned = Vec::new();
        reserve(&mut owned, parameters.len())?;
        owned.extend_from_slice(parameters);
        Ok(Binding {
            symbol,
            key,
            parameters: owned.into(),
            result: self.result_type(s)?,
            raw,
            fallthrough: false,
        })
    }
    pub fn register_external(
        &mut self,
        symbol: SymbolId,
        key: u32,
        parameters: &[Parameter],
        result: DataType,
    ) -> Result<()> {
        let s = self.script().get(symbol)?;
        if !s.is_external() || s.data_type() != DataType::Function {
            return Err(fault(FaultKind::Signature).at(symbol).types(
                FaultOperation::RegisterExternal,
                ExpectedType::ExternalFunction,
                GivenType::Symbol(s.into()),
            ));
        }
        let r = self.binding(symbol, key, parameters, result, false, false);
        let binding = self.note(r)?;
        let r = self.put_binding(binding, false);
        self.note(r)
    }
    pub fn register_external_named(
        &mut self,
        name: &[u8],
        key: u32,
        parameters: &[Parameter],
        result: DataType,
    ) -> Result<Option<SymbolId>> {
        let Some(s) = self.script().find_name(name) else {
            return Ok(None);
        };
        self.register_external(s.id(), key, parameters, result)?;
        Ok(Some(s.id()))
    }
    pub fn override_function(
        &mut self,
        symbol: SymbolId,
        key: u32,
        parameters: &[Parameter],
        result: DataType,
    ) -> Result<()> {
        let s = self.script().get(symbol)?;
        if s.is_external() {
            return Err(fault(FaultKind::Signature).at(symbol).types(
                FaultOperation::OverrideFunction,
                ExpectedType::ScriptCallable,
                GivenType::Symbol(s.into()),
            ));
        }
        let r = self.binding(symbol, key, parameters, result, false, true);
        let b = self.note(r)?;
        let r = self.put_binding(b, true);
        self.note(r)
    }
    pub fn override_raw(&mut self, symbol: SymbolId, key: u32) -> Result<()> {
        let s = self.script().get(symbol)?;
        if s.is_external() {
            return Err(fault(FaultKind::Signature).at(symbol).types(
                FaultOperation::OverrideFunction,
                ExpectedType::ScriptCallable,
                GivenType::Symbol(s.into()),
            ));
        }
        let r = self.binding(symbol, key, &[], DataType::Void, true, true);
        let b = self.note(r)?;
        let r = self.put_binding(b, true);
        self.note(r)
    }
    /// A raw override (see [`Self::override_raw`]) for script calls whose
    /// callback may decline the call: returning [`HostReturn::Bytecode`] runs the
    /// function's own bytecode instead. The stack must then hold as many entries
    /// as the callback found; the bytecode takes them as they are, so a callback
    /// that popped an argument to look at it pushes it back. Returning
    /// anything else completes or fails the call as for a raw override. The callback receives [`CallKind::RawOverride`].
    pub fn override_raw_or_bytecode(&mut self, symbol: SymbolId, key: u32) -> Result<()> {
        let s = self.script().get(symbol)?;
        if s.is_external() {
            return Err(fault(FaultKind::Signature).at(symbol).types(
                FaultOperation::OverrideFunction,
                ExpectedType::ScriptCallable,
                GivenType::Symbol(s.into()),
            ));
        }
        let r = self.binding(symbol, key, &[], DataType::Void, true, true);
        let mut b = self.note(r)?;
        b.fallthrough = true;
        let r = self.put_binding(b, true);
        self.note(r)
    }
    fn put_binding(&mut self, b: Binding, over: bool) -> Result<()> {
        if over {
            let address = self.script().get(b.symbol)?.address();
            let address = address.ok_or_else(|| fault(FaultKind::CodeBoundary))?;
            self.overrides.put(address as u32, b)
        } else {
            self.externals.put(b.symbol.index(), b)
        }
    }

    pub fn default_external_zero(&mut self, observer: Option<u32>) {
        self.default = DefaultBinding::Zero(observer);
    }
    pub fn default_external_raw(&mut self, key: u32) {
        self.default = DefaultBinding::Raw(key);
    }
    pub fn clear_default_external(&mut self) {
        self.default = DefaultBinding::Error;
    }
    /// Lenient repair: arithmetic and push failures receive integer
    /// zero; other operations continue with their partial effects intact. This
    /// does not undo pops, host mutations, or failed writes. Resource failures
    /// remain terminal and cannot be made recoverable by this helper.
    pub fn lenient_recovery<E>(&mut self, error: &VmError<E>) -> Result<Recovery> {
        if error.fault.is_terminal() {
            return Ok(Recovery::Fail);
        }
        let Some(ins) = error.instruction else {
            return Ok(Recovery::Fail);
        };
        use Opcode::*;
        if matches!(
            ins.op,
            Add | Sub
                | Mul
                | Div
                | Mod
                | Or
                | Andb
                | Lt
                | Gt
                | Orr
                | And
                | Lsl
                | Lsr
                | Lte
                | Eq
                | Neq
                | Gte
                | Plus
                | Negate
                | Not
                | Cmpl
                | Pushi
                | Pushv
                | Pushvi
                | Pushvv
        ) {
            self.push(Value::Int(0))?;
        }
        Ok(Recovery::Continue)
    }
}

/// Borrowed only for one callback. The host is never retained in this context.
pub struct HostContext<'v, 's> {
    pub(super) vm: &'v mut Vm<'s>,
}
impl<'s> HostContext<'_, 's> {
    pub fn vm(&mut self) -> &mut Vm<'s> {
        self.vm
    }
    #[inline]
    pub fn state(&self) -> &RuntimeState<'s> {
        self.vm.state()
    }
    #[inline]
    pub fn script(&self) -> &'s Script {
        self.vm.script()
    }
    pub fn call<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
        args: Vec<Argument>,
    ) -> VmResult<Option<Value>, H::Error> {
        self.vm.call(host, symbol, args)
    }
    pub fn push(&mut self, value: Value) -> Result<()> {
        self.vm.push(value)
    }
    pub fn push_reference(&mut self, symbol: SymbolId, index: usize) -> Result<()> {
        self.vm.push_reference(symbol, index)
    }
    pub fn pop_int<H: Host>(&mut self, host: &mut H) -> VmResult<i32, H::Error> {
        self.vm.pop_int(host)
    }
    pub fn pop_float<H: Host>(&mut self, host: &mut H) -> VmResult<f32, H::Error> {
        self.vm.pop_float(host)
    }
    pub fn pop_string<H: Host>(&mut self, host: &mut H) -> VmResult<Vec<u8>, H::Error> {
        self.vm.pop_string(host)
    }
    pub fn pop_instance<H: Host>(
        &mut self,
        host: &mut H,
    ) -> VmResult<Option<InstanceId>, H::Error> {
        self.vm.pop_instance(host)
    }
    #[inline]
    pub fn pop_reference(&mut self) -> Result<StackReference> {
        self.vm.pop_reference()
    }
    pub fn push_stack_reference(&mut self, r: StackReference) -> Result<()> {
        self.vm.push_stack_reference(r)
    }
    #[inline]
    pub fn current_instance(&self) -> Option<InstanceId> {
        self.vm.current_instance()
    }
    pub fn string_limit(&self) -> usize {
        self.vm.free_strings()
    }
}
