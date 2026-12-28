// Copyright (c) 2026 skejt23 (ZenKit Rust port)
// Copyright (c) 2021-2024 GothicKit Contributors.
// SPDX-License-Identifier: MIT
use super::machine::{Binding, DefaultBinding, Frame, StackValue};
use super::*;
enum Flow {
    Next,
    Jump,
    Return,
}

/// Parameter lists up to this length are copied without allocating.
const INLINE_PARAMETERS: usize = 16;
/// A copied parameter list; short lists stay inline.
struct Parameters {
    inline: [Parameter; INLINE_PARAMETERS],
    len: usize,
    heap: Vec<Parameter>,
}
impl Parameters {
    fn collect(len: usize, items: impl Iterator<Item = Parameter>) -> Result<Self> {
        let mut out = Self {
            inline: [Parameter::InstanceReference; INLINE_PARAMETERS],
            len,
            heap: Vec::new(),
        };
        if let Some(slots) = out.inline.get_mut(..len) {
            for (slot, p) in slots.iter_mut().zip(items) {
                *slot = p;
            }
        } else {
            reserve(&mut out.heap, len)?;
            out.heap.extend(items.take(len));
        }
        Ok(out)
    }
    fn as_slice(&self) -> &[Parameter] {
        self.inline.get(..self.len).unwrap_or(&self.heap)
    }
}
/// A binding copied for one callback, so a reentrant registration cannot
/// change the call in progress. The parameter list is shared, not copied.
struct CallBinding {
    symbol: SymbolId,
    key: u32,
    /// None for a raw binding, whose callback takes its arguments itself.
    parameters: Option<Arc<[Parameter]>>,
    result: DataType,
    fallthrough: bool,
}
impl CallBinding {
    #[inline]
    fn of(b: &Binding) -> Self {
        Self {
            symbol: b.symbol,
            key: b.key,
            parameters: (!b.raw).then(|| Arc::clone(&b.parameters)),
            result: b.result,
            fallthrough: b.fallthrough,
        }
    }
    fn override_kind(&self) -> CallKind {
        match self.parameters {
            Some(_) => CallKind::Override,
            None => CallKind::RawOverride,
        }
    }
}

fn returned(result: &HostReturn) -> GivenType {
    match result {
        HostReturn::Value(value) => GivenType::Value(value.data_type()),
        HostReturn::Void => GivenType::Void,
        HostReturn::StackHandled => GivenType::StackHandled,
        HostReturn::Bytecode => GivenType::Bytecode,
        HostReturn::Jump(_) => GivenType::Jump,
    }
}

/// What a raw callback may return: the position the script continues at, if not
/// after the call.
fn raw_target(symbol: SymbolId, result: &HostReturn) -> Result<Option<u32>> {
    match *result {
        HostReturn::StackHandled | HostReturn::Void => Ok(None),
        HostReturn::Jump(pc) => Ok(Some(pc)),
        _ => Err(refused(symbol, result)),
    }
}
fn refused(symbol: SymbolId, result: &HostReturn) -> Fault {
    fault(FaultKind::InvalidReturn).with_detail(FaultDetail::Return {
        callable: Some(symbol),
        expected: ReturnExpectation::StackHandledOrVoid,
        given: returned(result),
    })
}
/// Ends a call that no script instruction made: there is no position to move.
fn without_target(symbol: SymbolId, target: Option<u32>) -> Result<()> {
    match target {
        Some(pc) => Err(refused(symbol, &HostReturn::Jump(pc))),
        None => Ok(()),
    }
}

impl<'s> Vm<'s> {
    pub fn call_named<H: Host>(
        &mut self,
        host: &mut H,
        name: &[u8],
        args: Vec<Argument>,
    ) -> VmResult<Option<Value>, H::Error> {
        let id = self
            .script()
            .find_name(name)
            .ok_or_else(|| {
                Fault::missing_name(
                    FaultOperation::Call,
                    name,
                    self.state.limits.diagnostic_name_bytes,
                )
            })?
            .id();
        self.call(host, id, args)
    }
    /// Checked host call. Direct calls bypass address overrides, as in the source.
    /// Errors restore control/context and recursive snapshots, not global/host edits.
    pub fn call<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
        args: Vec<Argument>,
    ) -> VmResult<Option<Value>, H::Error> {
        self.call_inner(host, symbol, args, false)
    }
    /// Call and discard the returned stack entry without resolving a reference
    /// or copying its bytes.
    pub fn call_discard<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
        args: Vec<Argument>,
    ) -> VmResult<(), H::Error> {
        self.call_inner(host, symbol, args, true).map(|_| ())
    }
    fn call_inner<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
        args: Vec<Argument>,
        discard: bool,
    ) -> VmResult<Option<Value>, H::Error> {
        let s = self.script().get(symbol).map_err(Fault::from)?;
        self.validate_call(s, &args)?;
        let base = self.stack.len();
        let depth = self.frames.len();
        let pc = self.pc;
        let ip = self.ip;
        let context = self.context;
        let outer = self.invocations == 0 && self.host_depth == 0;
        if outer {
            self.fuel = self.state.limits.fuel;
            self.terminal = None;
        }
        self.invocations += 1;
        let result = (|| {
            for a in args {
                match a {
                    Argument::Value(v) => self.push(v)?,
                    Argument::Reference(r) => self.push_ref(r)?,
                }
            }
            let ty = self.result_type(s)?;
            self.enter(symbol, pc, ip)?;
            self.drive(host, depth)?;
            if let Some(kind) = self.terminal {
                return Err(fault(kind).into());
            }
            let result = if ty == DataType::Void || discard {
                None
            } else {
                Some(self.pop_typed(host, ty)?)
            };
            Ok(result)
        })();
        let result = result.map_err(|e| self.annotate(e));
        self.unwind(depth, base, pc, context);
        self.ip = ip;
        self.invocations -= 1;
        result
    }
    // Keep validation temporaries off the stack held across host reentry.
    #[inline(never)]
    fn validate_call(&self, s: SymbolRef<'_>, args: &[Argument]) -> Result<()> {
        if s.is_member() || s.data_type() != DataType::Function {
            return Err(fault(FaultKind::WrongType).at(s.id()).types(
                FaultOperation::Call,
                ExpectedType::TopLevelFunction,
                GivenType::Symbol(s.into()),
            ));
        }
        let params = self.script().parameters(s.id())?;
        if params.len() != args.len() {
            return Err(fault(FaultKind::Signature)
                .at(s.id())
                .with_detail(FaultDetail::Counts {
                    operation: FaultOperation::Call,
                    role: CountRole::Arguments,
                    expected: params.len(),
                    given: args.len(),
                }));
        }
        for (position, (p, a)) in params.zip(args).enumerate() {
            let good = match a {
                Argument::Value(v) => {
                    self.state.check_value(v)?;
                    value_matches(v, p.data_type())
                }
                Argument::Reference(r) => {
                    self.reference(r.symbol, r.index, r.context)?;
                    self.script().get(r.symbol)?.data_type() == p.data_type()
                }
            };
            if !good {
                let given = match a {
                    Argument::Value(v) => GivenType::Value(v.data_type()),
                    Argument::Reference(r) => {
                        GivenType::Reference(self.script().get(r.symbol)?.data_type())
                    }
                };
                return Err(fault(FaultKind::Signature).at(p.id()).with_detail(
                    FaultDetail::ParameterType {
                        operation: FaultOperation::Call,
                        callable: s.id(),
                        position,
                        expected: p.data_type(),
                        given,
                    },
                ));
            }
        }
        Ok(())
    }
    /// Checked low-level call for an existing argument stack and any callable
    /// function/prototype/instance entry. Leaves its repaired result on the stack.
    pub fn call_from_stack<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
    ) -> VmResult<(), H::Error> {
        let s = self.script().get(symbol).map_err(Fault::from)?;
        let n = self.parameter_count(s)?;
        let base = self.argument_base(n)?;
        let depth = self.frames.len();
        let pc = self.pc;
        let ip = self.ip;
        let context = self.context;
        if self.invocations == 0 && self.host_depth == 0 {
            self.fuel = self.state.limits.fuel;
            self.terminal = None;
        }
        self.invocations += 1;
        let result = (|| {
            self.enter(symbol, pc, ip)?;
            self.drive(host, depth)
        })();
        let result = result.map_err(|e| self.annotate(e));
        if result.is_err() {
            self.unwind(depth, base, pc, context);
            self.ip = ip;
        }
        self.invocations -= 1;
        result
    }
    /// Calls `symbol` with its arguments already on the stack and leaves its
    /// result there, dispatched as a script call is: a registered or default
    /// external, an override of the function (typed, raw, or raw that may hand
    /// the call back to the bytecode), or else its bytecode. Unlike
    /// [`Self::call_from_stack`], which always runs the bytecode. On failure the
    /// arguments and any partial result are removed; control and context are
    /// restored either way. A function variable is refused with
    /// [`FaultKind::WrongType`] and the stack left as it is: it declares no
    /// parameters, and [`RuntimeState::resolve_function`] gives the function it holds.
    pub fn invoke_from_stack<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
    ) -> VmResult<(), H::Error> {
        let s = self.script().get(symbol).map_err(Fault::from)?;
        if s.data_type() == DataType::Function && !s.is_const() {
            return Err(fault(FaultKind::WrongType)
                .at(symbol)
                .types(
                    FaultOperation::Call,
                    ExpectedType::Callable,
                    GivenType::Symbol(s.into()),
                )
                .into());
        }
        let n = self.parameter_count(s)?;
        let base = self.argument_base(n)?;
        let depth = self.frames.len();
        let pc = self.pc;
        let ip = self.ip;
        let context = self.context;
        if self.invocations == 0 && self.host_depth == 0 {
            self.fuel = self.state.limits.fuel;
            self.terminal = None;
        }
        self.invocations += 1;
        let result = (|| {
            if s.is_external() {
                if s.is_member() || s.data_type() != DataType::Function {
                    return Err(fault(FaultKind::WrongType)
                        .at(symbol)
                        .types(
                            FaultOperation::Call,
                            ExpectedType::ExternalFunction,
                            GivenType::Symbol(s.into()),
                        )
                        .into());
                }
                let binding = self.externals.find(symbol.index()).map(CallBinding::of);
                let target = self.external(host, symbol, binding, pc, ip)?;
                return Ok(without_target(symbol, target)?);
            }
            let over = s.address().and_then(|a| self.overrides.find(a as u32));
            if let Some(b) = over.map(CallBinding::of) {
                if !b.fallthrough {
                    let kind = b.override_kind();
                    let target = self.invoke(host, symbol, b, kind, pc, ip)?;
                    return Ok(without_target(symbol, target)?);
                }
                match self.offer_override(host, symbol, b.key)? {
                    HostReturn::Bytecode => {}
                    other => {
                        return Ok(without_target(symbol, raw_target(symbol, &other)?)?);
                    }
                }
            }
            self.enter(symbol, pc, ip)?;
            self.drive(host, depth)
        })();
        let result = result.map_err(|e| self.annotate(e));
        if result.is_err() {
            self.unwind(depth, base, pc, context);
        }
        self.pc = pc;
        self.ip = ip;
        self.context = context;
        self.invocations -= 1;
        result
    }
    /// Runs the code of the function running now from `from` on in a frame of its own, until
    /// it returns or, with `until`, comes to that position. Its variables are the running
    /// call's, and what a return gives stays on the stack; true when it returned. The
    /// running call goes on where it was. For callbacks the script called: without a
    /// running call it fails with [`FaultKind::StackUnderflow`].
    pub fn run_part<H: Host>(
        &mut self,
        host: &mut H,
        from: u32,
        until: Option<u32>,
    ) -> VmResult<bool, H::Error> {
        let running = self
            .frames
            .last()
            .ok_or_else(|| fault(FaultKind::StackUnderflow))?;
        let (symbol, result) = (running.trace.symbol, running.result);
        let base = self.frame_room(0)?;
        let depth = self.frames.len();
        let (pc, ip, context) = (self.pc, self.ip, self.context);
        self.frames.push(Frame {
            trace: FrameTrace {
                symbol,
                return_pc: pc,
                stack_base: base,
                context,
            },
            result,
            own_variables: false,
            locals: Vec::new(),
            local_cells: 0,
            local_bytes: 0,
            return_ip: ip,
        });
        self.invocations += 1;
        let outcome = (|| {
            self.jump(from)?;
            while self.frames.len() > depth {
                if self.frames.len() == depth + 1 && Some(self.pc) == until {
                    self.frames.truncate(depth);
                    return Ok(false);
                }
                self.advance(host)?;
            }
            Ok(true)
        })();
        let outcome = outcome.map_err(|e| self.annotate(e));
        if outcome.is_err() {
            self.unwind(depth, base, pc, context);
        }
        (self.pc, self.ip, self.context) = (pc, ip, context);
        self.invocations -= 1;
        outcome
    }
    /// Offers a call to a raw override that may decline it. On
    /// [`HostReturn::Bytecode`] it left as many stack entries as it found, and
    /// the bytecode is to run.
    fn offer_override<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
        key: u32,
    ) -> VmResult<HostReturn, H::Error> {
        let before = self.stack.len();
        let result = self.host(host, |h, cx| {
            h.call(
                cx,
                HostCall {
                    binding: key,
                    symbol,
                    kind: CallKind::RawOverride,
                    arguments: &mut [],
                },
            )
        })?;
        if matches!(result, HostReturn::Bytecode) && self.stack.len() != before {
            return Err(fault(FaultKind::InvalidReturn)
                .at(symbol)
                .with_detail(FaultDetail::Counts {
                    operation: FaultOperation::OverrideFunction,
                    role: CountRole::Arguments,
                    expected: before,
                    given: self.stack.len(),
                })
                .into());
        }
        Ok(result)
    }
    /// Goes on after a trap or raw callback: at `target`, or else after the
    /// current instruction. A target that starts no instruction moves nothing.
    #[inline]
    fn go_on(&mut self, target: Option<u32>) -> Result<Flow> {
        let Some(pc) = target else {
            return Ok(Flow::Next);
        };
        self.jump(pc)?;
        Ok(Flow::Jump)
    }
    /// Bind and initialize an existing instance. Old symbol aliases remain valid.
    /// SELF/current context are restored even if initialization fails; data edits
    /// and the new binding remain visible for inspection or retry.
    pub fn init_instance<H: Host>(
        &mut self,
        host: &mut H,
        id: InstanceId,
        symbol: SymbolId,
    ) -> VmResult<(), H::Error> {
        self.bind_instance(id, symbol)?;
        let old = self.context;
        let self_symbol = self.global_self();
        let old_self = if let Some(s) = self_symbol {
            Some(
                self.state
                    .global(s, 0)?
                    .as_instance()
                    .map_err(|error| error.at(s))?,
            )
        } else {
            None
        };
        // The context changes only once SELF holds the instance: a failed write leaves
        // both as they were.
        if let Some(s) = self_symbol {
            self.set_global(s, 0, Value::Instance(Some(id)))?;
        }
        self.context = Some(id);
        let result = self.call_from_stack(host, symbol);
        self.context = old;
        if let (Some(s), Some(v)) = (self_symbol, old_self) {
            self.set_global(s, 0, Value::Instance(v))?;
        }
        result
    }
    pub fn init_opaque_instance<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
    ) -> VmResult<InstanceId, H::Error> {
        let class = self
            .script()
            .class_of(symbol)
            .map_err(|error| {
                let fault = Fault::from(error);
                if self.script().get(symbol).is_ok() {
                    fault.at(symbol).with_detail(FaultDetail::Access {
                        operation: FaultOperation::InstanceBinding,
                    })
                } else {
                    fault
                }
            })?
            .id();
        let binding = if let Some(c) = self.state.registered_class(class)? {
            c
        } else {
            self.register_opaque(class)?
        };
        let id = self.allocate_opaque(symbol, binding)?;
        self.init_instance(host, id, symbol)?;
        Ok(id)
    }
    fn entry(&self, s: SymbolRef<'_>) -> Result<(u32, usize)> {
        if s.is_member()
            || s.is_external()
            || !matches!(
                s.data_type(),
                DataType::Function | DataType::Instance | DataType::Prototype
            )
        {
            return Err(fault(FaultKind::WrongType).at(s.id()).types(
                FaultOperation::Call,
                ExpectedType::ScriptCallable,
                GivenType::Symbol(s.into()),
            ));
        }
        let pc = s
            .address()
            .ok_or_else(|| fault(FaultKind::CodeBoundary).at(s.id()))? as u32;
        // The entry table holds the position of every symbol address that
        // starts an instruction.
        let Some(ip) = self.code.entry(s.index()) else {
            return Err(fault(FaultKind::CodeBoundary)
                .at(s.id())
                .with_detail(FaultDetail::Address { requested: pc }));
        };
        Ok((pc, ip))
    }
    /// Frames a call returning to `return_pc`, which starts the instruction at
    /// position `return_ip`. Faults in this order: missing arguments, the frame
    /// limit, then the callee's return signature.
    fn make_frame(&mut self, symbol: SymbolId, return_pc: u32, return_ip: usize) -> Result<()> {
        let s = self.script().get(symbol)?;
        let count = self.parameter_count(s)?;
        let base = self.frame_room(count)?;
        let result = self.result_type(s)?;
        self.push_frame(symbol, return_pc, return_ip, base, result)
    }
    /// Checks that `count` arguments are above the current frame floor and that
    /// one more frame fits, and returns the new frame's stack base.
    fn frame_room(&mut self, count: usize) -> Result<usize> {
        let base = self.argument_base(count)?;
        let rr = checked(
            self.frames.len(),
            1,
            self.state.limits.frames,
            LimitKind::Frames,
        );
        self.note(rr)?;
        let rr = reserve(&mut self.frames, 1);
        self.note(rr)?;
        Ok(base)
    }
    /// Pushes a frame after [`Self::frame_room`] returned `base`, with the
    /// result type derived from the callee or recorded by its binding.
    fn push_frame(
        &mut self,
        symbol: SymbolId,
        return_pc: u32,
        return_ip: usize,
        base: usize,
        result: DataType,
    ) -> Result<()> {
        let mut locals = Vec::new();
        let mut local_cells = 0;
        let mut local_bytes = 0;
        let own_variables = self.state.recursive_locals(symbol)?;
        if own_variables && self.frames.iter().any(|f| f.trace.symbol == symbol) {
            // Parameters are variables of the frame too: a recursive call
            // overwrites them just as it does the locals.
            let script = self.script();
            for l in script.parameters(symbol)?.chain(script.locals(symbol)?) {
                let values = &self.state.slots[l.index() as usize].values;
                // The saved descriptor is retained even when its array is empty.
                local_cells = checked(
                    local_cells,
                    values.len() + 1,
                    self.state
                        .limits
                        .snapshot_cells
                        .saturating_sub(self.snapshot_cells),
                    LimitKind::Snapshots,
                )?;
                let mut copied = Vec::new();
                reserve(&mut copied, values.len())?;
                for v in values.iter() {
                    local_bytes = checked(
                        local_bytes,
                        v.bytes_len(),
                        self.free_strings(),
                        LimitKind::Strings,
                    )?;
                    copied.push(v.try_copy(v.bytes_len())?);
                }
                reserve(&mut locals, 1)?;
                locals.push((l.id(), copied));
            }
        }
        self.temporary_bytes += local_bytes;
        self.snapshot_cells += local_cells;
        self.frames.push(Frame {
            trace: FrameTrace {
                symbol,
                return_pc,
                stack_base: base,
                context: self.context,
            },
            result,
            own_variables,
            locals,
            local_cells,
            local_bytes,
            return_ip,
        });
        Ok(())
    }
    fn enter(&mut self, symbol: SymbolId, return_pc: u32, return_ip: usize) -> Result<()> {
        let (pc, ip) = self.entry(self.script().get(symbol)?)?;
        let rr = self.make_frame(symbol, return_pc, return_ip);
        self.note(rr)?;
        self.pc = pc;
        self.ip = ip;
        Ok(())
    }
    fn restore_locals(&mut self, frame: &mut Frame) {
        for (symbol, values) in frame.locals.drain(..) {
            let slot = &mut self.state.slots[symbol.index() as usize];
            // A local the call never wrote still reads the shared initial cells, which
            // are what was saved.
            if matches!(slot.values, state::Cells::Initial(_)) {
                continue;
            }
            let before = slot.values.iter().map(Value::bytes_len).sum::<usize>();
            let after = values.iter().map(Value::bytes_len).sum::<usize>();
            self.state.bytes = self.state.bytes - before + after;
            self.state.cells = self.state.cells - slot.values.len() + values.len();
            slot.values = state::Cells::Own(values);
        }
        self.snapshot_cells -= frame.local_cells;
        self.temporary_bytes -= frame.local_bytes;
    }
    fn leave(&mut self) -> Result<()> {
        let frame = self
            .frames
            .last()
            .ok_or_else(|| fault(FaultKind::StackUnderflow))?;
        let FrameTrace {
            symbol,
            return_pc,
            stack_base: base,
            context,
        } = frame.trace;
        let (result, return_ip) = (frame.result, frame.return_ip);
        let own_variables = frame.own_variables;
        let remaining = self.stack.len().saturating_sub(base);
        let outcome = if result == DataType::Void {
            self.truncate_stack(base);
            Ok(())
        } else if remaining == 1 {
            Ok(())
        } else {
            self.repair_result(symbol, result, base, remaining)
        };
        let outcome = if own_variables {
            self.leave_own(outcome)
        } else {
            self.frames.truncate(self.frames.len() - 1);
            outcome
        };
        self.pc = return_pc;
        self.ip = return_ip;
        self.context = context;
        outcome
    }
    /// Leaves one result where a call returned none or more than one.
    #[inline(never)]
    fn repair_result(
        &mut self,
        symbol: SymbolId,
        result: DataType,
        base: usize,
        remaining: usize,
    ) -> Result<()> {
        if !self.policy.repair_returns {
            Err(fault(FaultKind::InvalidReturn)
                .at(symbol)
                .with_detail(FaultDetail::Counts {
                    operation: FaultOperation::Return,
                    role: CountRole::ReturnStack,
                    expected: 1,
                    given: remaining,
                }))
        } else if remaining == 0 {
            let value = default_value(result)?;
            self.push(value)
        } else {
            let value = self.stack.pop().unwrap();
            self.temporary_bytes -= value.bytes();
            self.truncate_stack(base);
            self.push_stack(value)
        }
    }
    /// Ends a call whose variables are its own (see [`Vm::set_recursive_locals`]).
    /// A result that names one of them becomes the value it holds now: the
    /// reference would read what is restored here or what a later call writes.
    #[cold]
    #[inline(never)]
    fn leave_own(&mut self, outcome: Result<()>) -> Result<()> {
        let Some(mut frame) = self.frames.pop() else {
            return outcome;
        };
        let value = outcome.and_then(|()| self.returned_variable(&frame));
        // The restore releases the snapshot before the value is charged.
        self.restore_locals(&mut frame);
        if let Some(value) = self.note(value)? {
            self.stack.pop();
            self.push(value)?;
        }
        Ok(())
    }
    /// The value of the parameter or local of `frame` that its result on top of
    /// the stack refers to, if it refers to one.
    fn returned_variable(&self, frame: &Frame) -> Result<Option<Value>> {
        // Without a result the top entry belongs to the caller.
        if frame.result == DataType::Void {
            return Ok(None);
        }
        let Some(StackValue::Reference(r)) = self.stack.last() else {
            return Ok(None);
        };
        let script = self.script();
        let symbol = frame.trace.symbol;
        let mut own = script.parameters(symbol)?.chain(script.locals(symbol)?);
        if !own.any(|v| v.id() == r.symbol) {
            return Ok(None);
        }
        // An instance pop reads the first element, whatever the index.
        let index = if frame.result == DataType::Instance {
            0
        } else {
            r.index
        };
        self.stacked_global(r.symbol, index)
            .map(|v| v.try_copy(v.bytes_len()))
            .transpose()
    }
    fn unwind(&mut self, depth: usize, base: usize, pc: u32, context: Option<InstanceId>) {
        while self.frames.len() > depth {
            let mut frame = self.frames.pop().unwrap();
            self.restore_locals(&mut frame);
        }
        self.truncate_stack(base);
        self.pc = pc;
        self.context = context;
    }
    fn annotate<E>(&self, mut e: VmError<E>) -> VmError<E> {
        if e.pc.is_none() {
            e.pc = Some(self.pc);
            e.instruction = self.code.instruction_at(self.pc).ok();
        }
        if e.frames.is_empty() {
            let n = self.frames.len().min(self.state.limits.trace_frames);
            if e.frames.try_reserve(n).is_ok() {
                e.frames
                    .extend(self.frames.iter().rev().take(n).map(|f| f.trace));
            } else {
                e.trace_truncated = true;
            }
            e.trace_truncated |= n < self.frames.len();
        }
        e
    }
    fn pop_typed<H: Host>(&mut self, host: &mut H, ty: DataType) -> VmResult<Value, H::Error> {
        Ok(match ty {
            DataType::Int => Value::Int(self.pop_int(host)?),
            DataType::Function => Value::Function(self.pop_int(host)?),
            DataType::Float => Value::Float(self.pop_float(host)?),
            DataType::String => Value::Bytes(self.pop_string(host)?),
            DataType::Instance => Value::Instance(self.pop_instance(host)?),
            _ => {
                return Err(fault(FaultKind::WrongType)
                    .types(
                        FaultOperation::StackPop,
                        ExpectedType::ReturnValue,
                        GivenType::Type(ty),
                    )
                    .into());
            }
        })
    }
    fn drive<H: Host>(&mut self, host: &mut H, depth: usize) -> VmResult<(), H::Error> {
        while self.frames.len() > depth {
            self.advance(host)?;
        }
        Ok(())
    }
    /// Executes one instruction.
    #[inline(always)]
    fn advance<H: Host>(&mut self, host: &mut H) -> VmResult<(), H::Error> {
        if let Some(kind) = self.terminal {
            return Err(self.annotate(fault(kind).into()));
        }
        if self.fuel == 0 {
            self.terminal = Some(FaultKind::Limit(LimitKind::Fuel));
            return Err(self.annotate(fault(FaultKind::Limit(LimitKind::Fuel)).into()));
        }
        self.fuel -= 1;
        let ip = self.code.locate(self.ip, self.pc).map_err(Fault::from)?;
        #[cfg(test)]
        if ip != self.ip {
            self.position_searches += 1;
        }
        let (ins, link) = self.code.step(ip);
        self.ip = ip;
        let result = self.execute(host, ins, ip, link);
        match result {
            Ok(Flow::Next) => {
                self.pc = self
                    .pc
                    .checked_add(u32::from(ins.size()))
                    .ok_or_else(|| fault(FaultKind::CodeBoundary))?;
                self.ip = ip + 1;
            }
            Ok(Flow::Jump) => {}
            Ok(Flow::Return) => self.leave()?,
            Err(e) => self.recover(host, ins, ip, e)?,
        }
        Ok(())
    }
    #[cold]
    #[inline(never)]
    fn recover<H: Host>(
        &mut self,
        host: &mut H,
        ins: Instruction,
        ip: usize,
        e: VmError<H::Error>,
    ) -> VmResult<(), H::Error> {
        let e = self.annotate(e);
        if e.fault.is_terminal() {
            self.terminal = Some(e.fault.kind);
            return Err(e);
        }
        let old_pc = self.pc;
        match self.host(host, |h, cx| h.exception(cx, &e))? {
            Recovery::Fail => return Err(e),
            Recovery::Continue => {
                if self.pc == old_pc {
                    self.pc = self
                        .pc
                        .checked_add(u32::from(ins.size()))
                        .ok_or_else(|| fault(FaultKind::CodeBoundary))?;
                    self.ip = ip + 1;
                }
            }
            Recovery::Return => self.leave()?,
            Recovery::Jump(pc) => self.jump(pc)?,
        }
        Ok(())
    }
    /// A cleared argument buffer for one callback; see [`Self::recycle_arguments`].
    fn argument_buffer(&mut self) -> Vec<Argument> {
        self.argument_buffers.pop().unwrap_or_default()
    }
    /// Returns a callback's buffer for reuse, dropping its arguments.
    fn recycle_arguments(&mut self, mut buffer: Vec<Argument>) {
        buffer.clear();
        if self.argument_buffers.try_reserve(1).is_ok() {
            self.argument_buffers.push(buffer);
        }
    }
    /// Pops the arguments for `params` into `out` in declaration order and
    /// returns the string bytes charged for them. Without `out` they are still
    /// popped, resolved and charged, then dropped.
    fn arguments<H: Host>(
        &mut self,
        host: &mut H,
        callable: SymbolId,
        params: &[Parameter],
        mut out: Option<&mut Vec<Argument>>,
    ) -> VmResult<usize, H::Error> {
        if let Some(args) = out.as_deref_mut() {
            let rr = reserve(args, params.len());
            self.note(rr)?;
        }
        let mut bytes = 0;
        let keep = out.is_some();
        let result = (|| {
            for (position, &p) in params.iter().enumerate().rev() {
                // Charge each owned value before resolving the next reference:
                // repeated references must not allocate an oversized packet first.
                let mut uncopied = 0;
                let value = (|| -> VmResult<Argument, H::Error> {
                    Ok(match p {
                        Parameter::Value(DataType::String)
                            if !keep && let Some(len) = self.global_string_len() =>
                        {
                            // An unkept string global is checked as its copy
                            // would be, then popped without copying it.
                            let rr = checked(0, len, self.free_strings(), LimitKind::Strings);
                            self.note(rr)?;
                            self.drop_top_scalar();
                            uncopied = len;
                            Argument::Value(Value::Bytes(Vec::new()))
                        }
                        Parameter::InstanceReference => {
                            let r = self.pop_reference()?.symbol()?;
                            let given = self
                                .script()
                                .get(r.symbol)
                                .map_err(Fault::from)?
                                .data_type();
                            if given != DataType::Instance {
                                return Err(fault(FaultKind::WrongType)
                                    .at(r.symbol)
                                    .types(
                                        FaultOperation::StackPop,
                                        ExpectedType::Exact(DataType::Instance),
                                        GivenType::Reference(given),
                                    )
                                    .into());
                            }
                            Argument::Reference(r)
                        }
                        Parameter::Value(t) => Argument::Value(self.pop_typed(host, t)?),
                    })
                })()
                .map_err(|mut error| {
                    if error.argument.is_none() {
                        let parameter = self
                            .script()
                            .parameters(callable)
                            .ok()
                            .and_then(|mut p| p.nth(position))
                            .map(|p| p.id());
                        error.argument = Some(ArgumentContext {
                            callable,
                            position,
                            parameter,
                        });
                    }
                    error
                })?;
                let added = match &value {
                    Argument::Value(v) => v.bytes_len() + uncopied,
                    Argument::Reference(_) => 0,
                };
                let rr = checked(0, added, self.free_strings(), LimitKind::Strings);
                self.note(rr)?;
                self.temporary_bytes += added;
                bytes += added;
                if let Some(args) = out.as_deref_mut() {
                    args.push(value);
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            self.temporary_bytes -= bytes;
            if let Some(args) = out {
                args.clear();
            }
            return Err(e);
        }
        if let Some(args) = out {
            args.reverse();
        }
        Ok(bytes)
    }
    /// Runs a bound callback. A raw one may give the position the script continues
    /// at; a typed one returns through its frame.
    fn invoke<H: Host>(
        &mut self,
        host: &mut H,
        selected: SymbolId,
        b: CallBinding,
        kind: CallKind,
        next: u32,
        return_ip: usize,
    ) -> VmResult<Option<u32>, H::Error> {
        let Some(parameters) = &b.parameters else {
            return self.invoke_raw(host, selected, b.key, kind);
        };
        let depth = self.frames.len();
        let old_pc = self.pc;
        let old_context = self.context;
        let base = self.frame_room(parameters.len())?;
        self.push_frame(b.symbol, next, return_ip, base, b.result)?;
        let mut arguments = self.argument_buffer();
        let result = (|| {
            let bytes = self.arguments(host, b.symbol, parameters, Some(&mut arguments))?;
            let result = self.host(host, |h, cx| {
                h.call(
                    cx,
                    HostCall {
                        binding: b.key,
                        symbol: selected,
                        kind,
                        arguments: &mut arguments,
                    },
                )
            });
            arguments.clear();
            self.temporary_bytes -= bytes;
            let result = result?;
            let given = returned(&result);
            match result {
                HostReturn::Void if b.result == DataType::Void => {}
                HostReturn::Value(value) if value_matches(&value, b.result) => self.push(value)?,
                _ => {
                    return Err(fault(FaultKind::InvalidReturn)
                        .at(selected)
                        .with_detail(FaultDetail::Return {
                            callable: Some(selected),
                            expected: ReturnExpectation::Type(b.result),
                            given,
                        })
                        .into());
                }
            }
            Ok(self.leave()?)
        })();
        self.recycle_arguments(arguments);
        if let Err(e) = result {
            let e = self.annotate(e);
            self.unwind(depth, base, old_pc, old_context);
            if b.result != DataType::Void && self.terminal.is_none() {
                self.push(default_value(b.result)?)?;
            }
            return Err(e);
        }
        Ok(None)
    }
    #[inline(never)]
    fn invoke_raw<H: Host>(
        &mut self,
        host: &mut H,
        selected: SymbolId,
        key: u32,
        kind: CallKind,
    ) -> VmResult<Option<u32>, H::Error> {
        let result = self.host(host, |h, cx| {
            h.call(
                cx,
                HostCall {
                    binding: key,
                    symbol: selected,
                    kind,
                    arguments: &mut [],
                },
            )
        })?;
        Ok(raw_target(selected, &result)?)
    }
    fn external<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
        binding: Option<CallBinding>,
        next: u32,
        return_ip: usize,
    ) -> VmResult<Option<u32>, H::Error> {
        if let Some(b) = binding {
            return self.invoke(host, symbol, b, CallKind::External, next, return_ip);
        }
        self.external_default(host, symbol)
    }
    #[inline(never)]
    fn external_default<H: Host>(
        &mut self,
        host: &mut H,
        symbol: SymbolId,
    ) -> VmResult<Option<u32>, H::Error> {
        match self.default {
            DefaultBinding::Error => Err(fault(FaultKind::MissingExternal).at(symbol).into()),
            DefaultBinding::Raw(key) => {
                let r = self.host(host, |h, cx| {
                    h.call(
                        cx,
                        HostCall {
                            binding: key,
                            symbol,
                            kind: CallKind::RawDefault,
                            arguments: &mut [],
                        },
                    )
                })?;
                Ok(raw_target(symbol, &r)?)
            }
            DefaultBinding::Zero(observer) => {
                let declared = self.script().parameters(symbol).map_err(Fault::from)?;
                let params = Parameters::collect(
                    declared.len(),
                    declared.map(|p| Parameter::Value(p.data_type())),
                )?;
                let ty = self.result_type(self.script().get(symbol).map_err(Fault::from)?)?;
                let mut args = observer.map(|_| self.argument_buffer());
                let bytes = self.arguments(host, symbol, params.as_slice(), args.as_mut());
                let bytes = match bytes {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        if let Some(args) = args {
                            self.recycle_arguments(args);
                        }
                        return Err(e);
                    }
                };
                let result = (|| {
                    if ty != DataType::Void {
                        self.push(default_value(ty)?)?;
                    }
                    if let Some(key) = observer {
                        let r = self.host(host, |h, cx| {
                            h.call(
                                cx,
                                HostCall {
                                    binding: key,
                                    symbol,
                                    kind: CallKind::DefaultExternal,
                                    arguments: args.as_deref_mut().unwrap_or_default(),
                                },
                            )
                        });
                        if let Some(args) = &mut args {
                            args.clear();
                        }
                        return Ok(raw_target(symbol, &r?)?);
                    }
                    Ok(None)
                })();
                self.temporary_bytes -= bytes;
                if let Some(args) = args {
                    self.recycle_arguments(args);
                }
                result
            }
        }
    }
    fn execute<H: Host>(
        &mut self,
        host: &mut H,
        ins: Instruction,
        ip: usize,
        link: u32,
    ) -> VmResult<Flow, H::Error> {
        use Opcode::*;
        match ins.op {
            Nop => Ok(Flow::Next),
            Rsr => Ok(Flow::Return),
            Movss => Err(fault(FaultKind::Unsupported).into()),
            Pushi => {
                let Operand::Immediate(n) = ins.operand else {
                    unreachable!()
                };
                self.push(Value::Int(n))?;
                Ok(Flow::Next)
            }
            Pushv | Pushvi | Pushvv => self.exec_push(host, ins),
            B | Bz => self.exec_branch(host, ins, link),
            Bl => self.exec_call(host, ins, ip, link),
            Be => self.exec_external(host, ins, ip),
            Gmovi => {
                let Operand::Symbol(i) = ins.operand else {
                    unreachable!()
                };
                let id = self.symbol_id(i)?;
                self.context = self.state.global(id, 0)?.as_instance()?;
                Ok(Flow::Next)
            }
            Movi | Movvf | Movf | Movs | Movvi => self.exec_move(host, ins.op),
            Addmovi | Submovi | Mulmovi | Divmovi => self.exec_compound(host, ins.op),
            Plus | Negate | Not | Cmpl => self.exec_unary(host, ins.op),
            Add | Sub | Mul | Div | Mod | Or | Andb | Lt | Gt | Lsl | Lsr | Lte | Eq | Neq
            | Gte | Orr | And => self.exec_binary(host, ins.op),
        }
    }
    fn symbol_id(&self, index: u32) -> Result<SymbolId> {
        self.script()
            .symbol(index)
            .map(|s| s.id())
            .ok_or_else(|| fault(FaultKind::InvalidHandle))
    }
    fn exec_push<H: Host>(&mut self, host: &mut H, ins: Instruction) -> VmResult<Flow, H::Error> {
        let (id, index) = match ins.operand {
            Operand::Symbol(i) => (self.symbol_id(i)?, 0),
            Operand::Element { symbol: i, index } => (self.symbol_id(i)?, usize::from(index)),
            _ => unreachable!(),
        };
        // The current context was checked when it was set; instances are never removed.
        let reference = Reference {
            symbol: id,
            index,
            context: self.context,
        };
        if ins.op == Opcode::Pushvv && index >= self.state.runtime_count(id)? {
            return Err(fault(FaultKind::Index)
                .at(id)
                .element(index)
                .with_detail(FaultDetail::Index {
                    operation: FaultOperation::Reference,
                    length: self.state.runtime_count(id)?,
                })
                .into());
        }
        if ins.op != Opcode::Pushvv && self.state.slots[id.index() as usize].trap {
            match self.host(host, |h, cx| h.access_trap(cx, reference))? {
                Trap::Default => self.push_stack(StackValue::Reference(reference))?,
                Trap::Value(v) => self.push(v)?,
                Trap::Reference(r) => self.push_ref(r)?,
                Trap::Handled => {}
                Trap::Jump(pc) => return Ok(self.go_on(Some(pc))?),
            }
        } else {
            self.push_stack(StackValue::Reference(reference))?;
        }
        Ok(Flow::Next)
    }
    fn exec_branch<H: Host>(
        &mut self,
        host: &mut H,
        ins: Instruction,
        target: u32,
    ) -> VmResult<Flow, H::Error> {
        let Operand::Address(pc) = ins.operand else {
            unreachable!()
        };
        if ins.op == Opcode::B || self.pop_int(host)? == 0 {
            // Validation resolved the target to an instruction boundary.
            self.pc = pc;
            self.ip = target as usize;
            Ok(Flow::Jump)
        } else {
            Ok(Flow::Next)
        }
    }
    fn exec_call<H: Host>(
        &mut self,
        host: &mut H,
        ins: Instruction,
        ip: usize,
        callee: u32,
    ) -> VmResult<Flow, H::Error> {
        let Operand::Address(pc) = ins.operand else {
            unreachable!()
        };
        // Validation resolved the call target to its last address alias.
        let id = self
            .script()
            .symbol(callee)
            .ok_or_else(|| {
                fault(FaultKind::NotFound).with_detail(FaultDetail::Address { requested: pc })
            })?
            .id();
        if let Some(b) = self.overrides.find(pc).map(CallBinding::of) {
            let next = ins.offset + u32::from(ins.size());
            if b.fallthrough {
                let target = match self.offer_override(host, id, b.key) {
                    Ok(HostReturn::Bytecode) => {
                        self.enter(id, next, ip + 1)?;
                        return Ok(Flow::Jump);
                    }
                    Ok(other) => raw_target(id, &other).map_err(VmError::from),
                    Err(e) => Err(e),
                };
                return self.finish_raw(id, target);
            }
            let kind = b.override_kind();
            let result = self.invoke(host, id, b, kind, next, ip + 1);
            if kind == CallKind::RawOverride {
                self.finish_raw(id, result)
            } else {
                result?;
                Ok(Flow::Jump)
            }
        } else {
            self.enter(id, ins.offset + u32::from(ins.size()), ip + 1)?;
            Ok(Flow::Jump)
        }
    }
    fn exec_external<H: Host>(
        &mut self,
        host: &mut H,
        ins: Instruction,
        ip: usize,
    ) -> VmResult<Flow, H::Error> {
        let Operand::Symbol(i) = ins.operand else {
            unreachable!()
        };
        let id = self.symbol_id(i)?;
        let binding = self.externals.find(i).map(CallBinding::of);
        let framed = binding.is_some();
        let next = ins.offset + u32::from(ins.size());
        let result = self.external(host, id, binding, next, ip + 1);
        if framed {
            result?;
            Ok(Flow::Jump)
        } else {
            self.finish_raw(id, result)
        }
    }
    /// Ends an unframed call of `symbol`. One that failed, also for the position
    /// it asked for, leaves the default of the declared result on the stack.
    fn finish_raw<E>(
        &mut self,
        symbol: SymbolId,
        target: VmResult<Option<u32>, E>,
    ) -> VmResult<Flow, E> {
        let e = match target {
            Ok(target) => match self.go_on(target) {
                Ok(flow) => return Ok(flow),
                Err(e) => e.into(),
            },
            Err(e) => e,
        };
        if self.terminal.is_none() && !e.fault.is_terminal() {
            let ty = self.result_type(self.script().get(symbol).map_err(Fault::from)?)?;
            if ty != DataType::Void {
                self.push(default_value(ty)?)?;
            }
        }
        Err(e)
    }
    fn exec_move<H: Host>(&mut self, host: &mut H, op: Opcode) -> VmResult<Flow, H::Error> {
        use Opcode::*;
        let target = self.pop_reference()?;
        if let StackReference::Temporary(_) = target {
            if op != Movs {
                return Err(fault(FaultKind::WrongType)
                    .types(
                        FaultOperation::ReferenceWrite,
                        ExpectedType::SymbolReference,
                        GivenType::Value(DataType::String),
                    )
                    .into());
            }
            self.pop_string(host)?;
            return Ok(Flow::Next);
        }
        let target = target.symbol()?;
        if op == Movvi {
            let value = self.pop_instance(host)?;
            self.set_global(target.symbol, 0, Value::Instance(value))?;
        } else {
            let value = match op {
                Movi | Movvf => Value::Int(self.pop_int(host)?),
                Movf => Value::Float(self.pop_float(host)?),
                Movs => Value::Bytes(self.pop_string(host)?),
                _ => unreachable!(),
            };
            self.write_stacked(host, target, value)?;
        }
        Ok(Flow::Next)
    }
    fn exec_compound<H: Host>(&mut self, host: &mut H, op: Opcode) -> VmResult<Flow, H::Error> {
        use Opcode::*;
        let target = self.pop_reference()?.symbol()?;
        let b = self.pop_int(host)?;
        if op == Divmovi && b == 0 {
            return Err(fault(FaultKind::DivisionByZero).into());
        }
        let s = self.script().get(target.symbol).map_err(Fault::from)?;
        if s.is_const() && !self.policy.ignore_const {
            return Err(fault(FaultKind::Constant)
                .at(target.symbol)
                .with_detail(FaultDetail::Access {
                    operation: FaultOperation::ReferenceWrite,
                })
                .into());
        }
        if s.is_member() && target.context.is_none() && self.policy.allow_null_members {
            return Ok(Flow::Next);
        }
        let a = self
            .read_stacked(host, target)?
            .as_int()
            .map_err(|e| e.extracted(Some(target.symbol)))?;
        let value = match op {
            Addmovi => a.wrapping_add(b),
            Submovi => a.wrapping_sub(b),
            Mulmovi => a.wrapping_mul(b),
            Divmovi => a
                .checked_div(b)
                .ok_or_else(|| fault(FaultKind::DivisionOverflow))?,
            _ => unreachable!(),
        };
        self.write_stacked(host, target, Value::Int(value))?;
        Ok(Flow::Next)
    }
    fn exec_unary<H: Host>(&mut self, host: &mut H, op: Opcode) -> VmResult<Flow, H::Error> {
        use Opcode::*;
        let a = self.pop_int(host)?;
        let n = match op {
            Plus => a,
            Negate => a.wrapping_neg(),
            Not => i32::from(a == 0),
            Cmpl => !a,
            _ => unreachable!(),
        };
        self.push(Value::Int(n))?;
        Ok(Flow::Next)
    }
    fn exec_binary<H: Host>(&mut self, host: &mut H, op: Opcode) -> VmResult<Flow, H::Error> {
        use Opcode::*;
        let a = self.pop_int(host)?;
        let b = self.pop_int(host)?;
        let n = match op {
            Add => a.wrapping_add(b),
            Sub => a.wrapping_sub(b),
            Mul => a.wrapping_mul(b),
            Div | Mod => {
                if b == 0 {
                    return Err(fault(FaultKind::DivisionByZero).into());
                }
                if a == i32::MIN && b == -1 {
                    return Err(fault(FaultKind::DivisionOverflow).into());
                }
                if op == Div { a / b } else { a % b }
            }
            Or => a | b,
            Andb => a & b,
            Lt => i32::from(a < b),
            Gt => i32::from(a > b),
            Lte => i32::from(a <= b),
            Gte => i32::from(a >= b),
            Eq => i32::from(a == b),
            Neq => i32::from(a != b),
            Orr => i32::from(a != 0 || b != 0),
            And => i32::from(a != 0 && b != 0),
            Lsl | Lsr => {
                if !(0..32).contains(&b) {
                    return Err(fault(FaultKind::ShiftCount).into());
                }
                if op == Lsl {
                    a.wrapping_shl(b as u32)
                } else {
                    a >> b
                }
            }
            _ => unreachable!(),
        };
        self.push(Value::Int(n))?;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daedalus::Limits as ScriptLimits;

    fn word(out: &mut Vec<u8>, n: u32) {
        out.extend_from_slice(&n.to_le_bytes());
    }
    fn op(code: &mut Vec<u8>, opcode: u8, operand: u32) {
        code.push(opcode);
        word(code, operand);
    }
    /// A symbol with `count | type << 12 | flags << 16` properties and one data word.
    fn sym(name: &[u8], ty: u32, flags: u32, vary: u32, data: u32) -> Vec<u8> {
        let mut out = Vec::new();
        word(&mut out, 1);
        out.extend_from_slice(name);
        out.push(10);
        word(&mut out, vary);
        word(&mut out, ty << 12 | flags << 16);
        for _ in 0..5 {
            word(&mut out, 0);
        }
        word(&mut out, data);
        word(&mut out, u32::MAX);
        out
    }
    fn script(symbols: &[Vec<u8>], code: &[u8]) -> Script {
        let mut bytes = vec![50];
        word(&mut bytes, symbols.len() as u32);
        for i in 0..symbols.len() {
            word(&mut bytes, i as u32);
        }
        for s in symbols {
            bytes.extend_from_slice(s);
        }
        word(&mut bytes, code.len() as u32);
        bytes.extend_from_slice(code);
        Script::from_bytes(&bytes, ScriptLimits::default()).unwrap()
    }
    /// Answers externals with void, calls F again from inside the first one,
    /// and continues after every fault.
    struct Lenient {
        nested: Option<SymbolId>,
    }
    impl Host for Lenient {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: HostCall<'_>,
        ) -> VmResult<HostReturn, Self::Error> {
            if let Some(f) = self.nested.take() {
                cx.call(self, f, Vec::new())?;
            }
            Ok(HostReturn::Void)
        }
        fn exception(
            &mut self,
            _: &mut HostContext<'_, '_>,
            _: &VmError<Self::Error>,
        ) -> VmResult<Recovery, Self::Error> {
            Ok(Recovery::Continue)
        }
    }

    #[test]
    fn calls_returns_reentry_and_recovery_keep_the_position_hint_current() {
        // F: BL G; BE EXT; PUSHI 0; PUSHI 1; DIV; BL G; BE EXT; RSR.  G: BE EXT; RSR
        let mut code = Vec::new();
        let g = 32;
        op(&mut code, 61, g);
        op(&mut code, 62, 2);
        op(&mut code, 64, 0);
        op(&mut code, 64, 1);
        code.push(3);
        op(&mut code, 61, g);
        op(&mut code, 62, 2);
        code.push(60);
        assert_eq!(code.len() as u32, g);
        op(&mut code, 62, 2);
        code.push(60);
        let script = script(
            &[
                sym(b"F", 5, 1, 0, 0),
                sym(b"G", 5, 1, 0, g),
                sym(b"EXT", 5, 9, 0, u32::MAX),
            ],
            &code,
        );
        let f = script.symbol(0).unwrap().id();
        let mut vm = Vm::new(
            script.validate_code(DecodeLimits::default()).unwrap(),
            Policy::default(),
            Limits::default(),
        )
        .unwrap();
        vm.register_external(script.symbol(2).unwrap().id(), 1, &[], DataType::Void)
            .unwrap();
        let mut host = Lenient { nested: Some(f) };
        vm.call(&mut host, f, Vec::new()).unwrap();
        assert!(host.nested.is_none());
        // The division faulted twice (outer and nested run) and was continued.
        assert_eq!(vm.position_searches, 0);
    }

    /// A callback runs the rest of the function first and then the part before it.
    struct Parts;
    impl Host for Parts {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall<'_>,
        ) -> VmResult<HostReturn, Self::Error> {
            if call.kind == CallKind::RawOverride {
                let vm = cx.vm();
                let depth = vm.call_depth();
                assert!(vm.run_part(self, 20, None)?, "the rest returns");
                assert!(!vm.run_part(self, 10, Some(20))?, "the part ends");
                assert_eq!((vm.call_depth(), vm.pc()), (depth, 0));
                return Ok(HostReturn::Jump(30));
            }
            Ok(HostReturn::Void)
        }
    }

    #[test]
    fn a_part_of_the_running_function_runs_until_it_returns_or_comes_to_its_end() {
        // F: BL G; BL G; |10| PUSHI 1; PUSHI 2; |20| PUSHI 7; PUSHI 8; |30| RSR.  G: RSR
        let mut code = Vec::new();
        op(&mut code, 61, 31);
        op(&mut code, 61, 31);
        for n in [1, 2, 7, 8] {
            op(&mut code, 64, n);
        }
        code.extend([60, 60]);
        let script = script(&[sym(b"F", 5, 1 | 2, 2, 0), sym(b"G", 5, 1, 0, 31)], &code);
        let [f, g] = [0, 1].map(|i| script.symbol(i).unwrap().id());
        let mut vm = Vm::new(
            script.validate_code(DecodeLimits::default()).unwrap(),
            Policy::default(),
            Limits::default(),
        )
        .unwrap();
        vm.override_raw(g, 1).unwrap();
        let result = vm.call(&mut Parts, f, Vec::new()).unwrap();
        assert_eq!(result.and_then(|v| v.as_int().ok()), Some(2));
        assert_eq!((vm.stack_len(), vm.call_depth()), (0, 0));
    }

    /// Class C, its instances I and J (initializer at 0: return) and SELF.
    fn instances() -> Script {
        let of_class = |name: &[u8], flags: u32| {
            let mut s = sym(name, 7, flags, 0, 0);
            let end = s.len();
            s[end - 4..].copy_from_slice(&0u32.to_le_bytes());
            s
        };
        script(
            &[
                sym(b"C", 4, 0, 0, 0),
                of_class(b"I", 1),
                of_class(b"J", 1),
                of_class(b"SELF", 0),
            ],
            &[60],
        )
    }

    #[test]
    fn a_binding_that_cannot_copy_its_cells_inside_a_callback_ends_the_run() {
        let script = instances();
        let id = |i: u32| script.symbol(i).unwrap().id();
        let mut vm = Vm::new(
            script.validate_code(DecodeLimits::default()).unwrap(),
            Policy::default(),
            Limits::default(),
        )
        .unwrap();
        let class = vm.register_opaque(id(0)).unwrap();
        let instance = vm.allocate_opaque(id(1), class).unwrap();
        vm.state.copies_before_failure = Some(0);
        // Outside a run the failure is reported and the machine stays usable.
        assert_eq!(
            vm.bind_instance(instance, id(2)).unwrap_err().kind,
            FaultKind::Allocation
        );
        assert_eq!(vm.terminal, None);
        // Inside a host callback it is terminal even if the host drops the error.
        vm.host_depth = 1;
        assert_eq!(
            vm.bind_instance(instance, id(2)).unwrap_err().kind,
            FaultKind::Allocation
        );
        assert_eq!(vm.terminal, Some(FaultKind::Allocation));
        // The failed binding changed nothing.
        assert_eq!(
            vm.state.global(id(2), 0).unwrap().as_instance().unwrap(),
            None
        );
    }

    #[test]
    fn an_initialization_that_cannot_write_self_keeps_the_context() {
        let script = instances();
        let id = |i: u32| script.symbol(i).unwrap().id();
        let mut vm = Vm::new(
            script.validate_code(DecodeLimits::default()).unwrap(),
            Policy::default(),
            Limits::default(),
        )
        .unwrap();
        let class = vm.register_opaque(id(0)).unwrap();
        let instance = vm.allocate_opaque(id(1), class).unwrap();
        // I already has its own cell; the first write to SELF has to copy and fails.
        vm.state.copies_before_failure = Some(0);
        let mut host = Lenient { nested: None };
        let error = vm.init_instance(&mut host, instance, id(1)).unwrap_err();
        assert_eq!(error.fault.kind, FaultKind::Allocation);
        assert_eq!(vm.current_instance(), None);
        assert_eq!(
            vm.state.global(id(3), 0).unwrap().as_instance().unwrap(),
            None
        );
        // With memory again the same call initializes and restores both.
        vm.state.copies_before_failure = None;
        vm.init_instance(&mut host, instance, id(1)).unwrap();
        assert_eq!(vm.current_instance(), None);
        assert_eq!(
            vm.state.global(id(3), 0).unwrap().as_instance().unwrap(),
            None
        );
    }

    #[test]
    fn a_script_with_more_cells_than_the_limit_builds_no_shared_cells() {
        // A variable function symbol holds one data word in the file and `count` cells
        // at run time.
        let mut f = sym(b"F", 5, 0, 0, 0);
        let properties = 4 + 1 + 1 + 4;
        f[properties..properties + 4].copy_from_slice(&(4095u32 | 5 << 12).to_le_bytes());
        let script = script(&[f], &[60]);
        let limits = Limits {
            cells: 1000,
            ..Limits::default()
        };
        assert_eq!(
            RuntimeState::new(&script, limits).unwrap_err().kind,
            FaultKind::Limit(LimitKind::Cells)
        );
        assert!(script.initial_cells.get().is_none());
        let mut state = RuntimeState::new(&script, Limits::default()).unwrap();
        assert_eq!(state.cell_count(), 1 + 4095);
        assert!(script.initial_cells.get().is_some());
        // Growing by nothing copies nothing.
        let f = script.symbol(0).unwrap().id();
        state.copies_before_failure = Some(0);
        state.grow(f, 0).unwrap();
        assert_eq!(state.grow(f, 1).unwrap_err().kind, FaultKind::Allocation);
    }

    #[test]
    fn a_script_with_more_string_bytes_than_the_limit_builds_no_shared_cells() {
        // One string variable holding "abcdef".
        let mut text = Vec::new();
        word(&mut text, 1);
        text.extend_from_slice(
            b"T
",
        );
        word(&mut text, 0);
        word(&mut text, 1 | 3 << 12);
        for _ in 0..5 {
            word(&mut text, 0);
        }
        text.extend_from_slice(
            b"abcdef
",
        );
        word(&mut text, u32::MAX);
        let script = script(&[text], &[60]);
        let limits = Limits {
            string_bytes: 5,
            ..Limits::default()
        };
        assert_eq!(
            RuntimeState::new(&script, limits).unwrap_err().kind,
            FaultKind::Limit(LimitKind::Strings)
        );
        assert!(script.initial_cells.get().is_none());
        let state = RuntimeState::new(&script, Limits::default()).unwrap();
        assert_eq!(state.string_bytes(), 6);
    }

    #[test]
    fn parameter_copies_are_inline_up_to_the_limit_and_exact_beyond_it() {
        for len in [0, 1, INLINE_PARAMETERS, INLINE_PARAMETERS + 1, 40] {
            let list: Vec<Parameter> = (0..len)
                .map(|i| {
                    if i % 3 == 0 {
                        Parameter::InstanceReference
                    } else {
                        Parameter::Value(DataType::Int)
                    }
                })
                .collect();
            let copy = Parameters::collect(len, list.iter().copied()).unwrap();
            assert_eq!(copy.as_slice(), list.as_slice());
            assert_eq!(copy.heap.is_empty(), len <= INLINE_PARAMETERS);
        }
    }
}
