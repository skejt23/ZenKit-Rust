use std::convert::Infallible;
use zenkit::daedalus::{self, DataType, DecodeLimits, Script, SymbolId, vm::*};

fn word(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn sym(
    name: &[u8],
    ty: u32,
    count: u32,
    flags: u32,
    vary: u32,
    data: &[u8],
    parent: i32,
) -> Vec<u8> {
    let mut out = Vec::new();
    word(&mut out, 1);
    out.extend_from_slice(name);
    out.push(10);
    word(&mut out, vary);
    word(&mut out, count | ty << 12 | flags << 16);
    for _ in 0..5 {
        word(&mut out, 0);
    }
    out.extend_from_slice(data);
    word(&mut out, parent as u32);
    out
}
fn program(symbols: Vec<Vec<u8>>, code: Vec<u8>) -> Script {
    let mut bytes = vec![50];
    word(&mut bytes, symbols.len() as u32);
    for i in 0..symbols.len() {
        word(&mut bytes, i as u32);
    }
    for s in symbols {
        bytes.extend(s);
    }
    word(&mut bytes, code.len() as u32);
    bytes.extend(code);
    Script::from_bytes(&bytes, daedalus::Limits::default()).unwrap()
}
fn op(code: &mut Vec<u8>, opcode: u8, value: u32) {
    code.push(opcode);
    word(code, value);
}
fn id(script: &Script, index: u32) -> SymbolId {
    script.symbol(index).unwrap().id()
}

#[test]
fn actual_host_api_supports_same_handler_reentry_and_member_bridge() {
    let mut code = Vec::new();
    op(&mut code, 62, 1);
    code.push(60);
    op(&mut code, 64, 42);
    op(&mut code, 65, 3);
    code.extend([9, 60]);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 0, 11, 2, &u32::MAX.to_le_bytes(), -1),
            sym(b"C", 4, 0, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"C.VALUE", 2, 1, 4, 0, &[], 2),
            sym(b"I", 7, 0, 1, 0, &6u32.to_le_bytes(), 2),
            sym(b"SELF", 7, 0, 0, 0, &0u32.to_le_bytes(), 2),
        ],
        code,
    );
    struct App {
        function: SymbolId,
        depth: usize,
        calls: usize,
        value: i32,
    }
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            assert_eq!(call.binding, 10);
            assert!(call.arguments.is_empty());
            self.calls += 1;
            self.depth += 1;
            let value = if self.depth < 3 {
                cx.call(self, self.function, Vec::new())?
                    .unwrap()
                    .as_int()?
                    + 1
            } else {
                7
            };
            self.depth -= 1;
            Ok(HostReturn::Value(Value::Int(value)))
        }
        fn get_member(
            &mut self,
            _cx: &mut HostContext<'_, '_>,
            key: HostKey,
            member: MemberKey,
            index: usize,
        ) -> VmResult<Value, Self::Error> {
            assert_eq!(key, HostKey(99));
            assert_eq!((member.key, index), (4, 0));
            Ok(Value::Int(self.value))
        }
        fn set_member(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            key: HostKey,
            member: MemberKey,
            index: usize,
            value: Value,
        ) -> VmResult<(), Self::Error> {
            assert_eq!(key, HostKey(99));
            assert_eq!((member.key, index), (4, 0));
            let nested = cx
                .call(self, self.function, Vec::new())?
                .unwrap()
                .as_int()?;
            self.value = value.as_int()? + nested;
            Ok(())
        }
    }
    let mut host = App {
        function: id(&script, 0),
        depth: 0,
        calls: 0,
        value: 0,
    };
    let mut vm = Vm::new(
        script.validate_code(DecodeLimits::default()).unwrap(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.register_external(id(&script, 1), 10, &[], DataType::Int)
        .unwrap();
    assert_eq!(
        vm.call(&mut host, id(&script, 0), Vec::new())
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        9
    );
    assert_eq!(host.calls, 3);
    assert_eq!((vm.call_depth(), vm.stack_len()), (0, 0));
    let class = vm
        .register_class(
            id(&script, 2),
            &[MemberSpec {
                name: b"C.VALUE",
                kind: MemberType::Int,
                capacity: 1,
                key: 4,
            }],
        )
        .unwrap();
    let instance = vm
        .allocate_host(id(&script, 4), class, HostKey(99))
        .unwrap();
    vm.init_instance(&mut host, instance, id(&script, 4))
        .unwrap();
    assert_eq!(host.value, 51);
    assert_eq!(host.calls, 6);
    assert_eq!(vm.current_instance(), None);
    assert_eq!(
        vm.state()
            .global(id(&script, 5), 0)
            .unwrap()
            .as_instance()
            .unwrap(),
        None
    );
    let r = vm.reference(id(&script, 3), 0, Some(instance)).unwrap();
    assert_eq!(
        vm.read_reference(&mut host, r).unwrap().as_int().unwrap(),
        51
    );
    let state = vm.into_state();
    assert_eq!(
        state.instance_backend(instance).unwrap(),
        InstanceBackend::Host(HostKey(99))
    );
    drop(state);
    assert_eq!(host.value, 51);
}

#[test]
fn runtime_growth_can_enable_previously_out_of_range_indexed_bytecode() {
    let mut code = Vec::new();
    code.push(245);
    word(&mut code, 1);
    code.push(1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"A", 2, 1, 0, 0, &10u32.to_le_bytes(), -1),
        ],
        code,
    );
    assert!(script.validate_code(DecodeLimits::default()).is_err());
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(
        vm.call(&mut NoHost, id(&script, 0), Vec::new())
            .unwrap_err()
            .fault
            .kind,
        FaultKind::Index
    );
    vm.grow(id(&script, 1), 1).unwrap();
    vm.set_global(id(&script, 1), 1, Value::Int(37)).unwrap();
    assert_eq!(
        vm.call(&mut NoHost, id(&script, 0), Vec::new())
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        37
    );
    assert_eq!(script.symbol(1).unwrap().count(), 1);
}

#[test]
fn runtimes_of_one_script_write_their_own_copy_of_the_shared_initial_cells() {
    let script = program(
        vec![
            sym(b"TEXT", 3, 1, 0, 0, b"first\n", -1),
            sym(
                b"N",
                2,
                2,
                0,
                0,
                &[7u32.to_le_bytes(), 9u32.to_le_bytes()].concat(),
                -1,
            ),
        ],
        vec![60],
    );
    let limits = Limits::default();
    let mut written = RuntimeState::new(&script, limits).unwrap();
    let untouched = RuntimeState::new(&script, limits).unwrap();
    let (text, n) = (id(&script, 0), id(&script, 1));
    written
        .set_global(text, 0, Value::Bytes(b"second, longer".to_vec()))
        .unwrap();
    written.set_global(n, 1, Value::Int(11)).unwrap();
    written.grow(n, 1).unwrap();
    assert_eq!(
        written.global(text, 0).unwrap().as_bytes().unwrap(),
        b"second, longer"
    );
    assert_eq!(written.global(n, 0).unwrap().as_int().unwrap(), 7);
    assert_eq!(written.global(n, 1).unwrap().as_int().unwrap(), 11);
    assert_eq!(written.runtime_count(n).unwrap(), 3);
    assert_eq!(written.string_bytes(), 14);
    // The other runtime, and one made afterwards, still read the script's values.
    let later = RuntimeState::new(&script, limits).unwrap();
    for state in [&untouched, &later] {
        assert_eq!(state.global(text, 0).unwrap().as_bytes().unwrap(), b"first");
        assert_eq!(state.global(n, 1).unwrap().as_int().unwrap(), 9);
        assert_eq!(state.runtime_count(n).unwrap(), 2);
        assert_eq!(state.string_bytes(), 5);
    }
}

#[test]
fn machines_sharing_one_code_index_check_indexed_bounds_against_their_own_growth() {
    let mut code = Vec::new();
    code.push(245);
    word(&mut code, 1);
    code.push(1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"A", 2, 1, 0, 0, &10u32.to_le_bytes(), -1),
        ],
        code,
    );
    let shared = std::sync::Arc::new(
        script
            .validate_runtime_code(DecodeLimits::default())
            .unwrap(),
    );
    let mut grown = Vm::new(shared.clone(), Policy::default(), Limits::default()).unwrap();
    let mut fixed = Vm::new(shared.clone(), Policy::default(), Limits::default()).unwrap();
    assert_eq!(std::sync::Arc::strong_count(&shared), 3);

    grown.grow(id(&script, 1), 1).unwrap();
    grown.set_global(id(&script, 1), 1, Value::Int(37)).unwrap();
    assert_eq!(
        grown
            .call(&mut NoHost, id(&script, 0), Vec::new())
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        37
    );
    assert_eq!(
        fixed
            .call(&mut NoHost, id(&script, 0), Vec::new())
            .unwrap_err()
            .fault
            .kind,
        FaultKind::Index
    );

    // A state from a different Script cannot pair with the shared index.
    let other = program(
        vec![sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1)],
        vec![60],
    );
    let foreign = Vm::from_script(
        &other,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap()
    .into_state();
    assert_eq!(
        Vm::with_state(shared.clone(), foreign, Policy::default())
            .unwrap_err()
            .kind,
        FaultKind::InvalidHandle
    );
    drop((grown, fixed));
    assert_eq!(std::sync::Arc::strong_count(&shared), 1);
}

#[test]
fn fuel_failure_cannot_be_recovered() {
    let mut code = Vec::new();
    op(&mut code, 75, 0);
    let script = program(vec![sym(b"F", 5, 0, 1, 0, &0u32.to_le_bytes(), -1)], code);
    struct Recover(usize);
    impl Host for Recover {
        type Error = Infallible;
        fn exception(
            &mut self,
            _: &mut HostContext<'_, '_>,
            _: &VmError<Self::Error>,
        ) -> VmResult<Recovery, Self::Error> {
            self.0 += 1;
            Ok(Recovery::Continue)
        }
    }
    let mut vm = Vm::new(
        script.validate_code(DecodeLimits::default()).unwrap(),
        Policy::default(),
        Limits {
            fuel: 3,
            ..Limits::default()
        },
    )
    .unwrap();
    let mut host = Recover(0);
    let e = vm.call(&mut host, id(&script, 0), Vec::new()).unwrap_err();
    assert_eq!(e.fault.kind, FaultKind::Limit(LimitKind::Fuel));
    assert_eq!(host.0, 0);
    assert_eq!(vm.call_depth(), 0);
}

fn string_packet_script(arguments: u32) -> Script {
    let mut code = Vec::new();
    for _ in 0..arguments {
        op(&mut code, 65, arguments + 2);
    }
    op(&mut code, 62, 1);
    code.push(60);
    let mut symbols = vec![
        sym(b"F", 5, 0, 1, 0, &0u32.to_le_bytes(), -1),
        sym(b"EXT", 5, arguments, 9, 0, &u32::MAX.to_le_bytes(), -1),
    ];
    for _ in 0..arguments {
        symbols.push(sym(b"PARAM", 3, 1, 0, 0, b"\n", -1));
    }
    symbols.push(sym(b"TEXT", 3, 1, 0, 0, b"four\n", -1));
    program(symbols, code)
}

#[test]
fn callback_arguments_stay_charged_through_registered_and_default_reentry() {
    struct App {
        calls: usize,
        remaining: usize,
    }
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            self.calls += 1;
            self.remaining = cx.string_limit();
            assert_eq!(call.arguments.len(), 2);
            // Deliberately swallow this resource failure: it still terminates the invocation.
            assert_eq!(
                cx.vm().push_string(b"x").unwrap_err().kind,
                FaultKind::Limit(LimitKind::Strings)
            );
            Ok(HostReturn::Void)
        }
    }
    let script = string_packet_script(2);
    for registered in [false, true] {
        let mut vm = Vm::from_script(
            &script,
            DecodeLimits::default(),
            Policy::default(),
            Limits {
                string_bytes: 12,
                ..Limits::default()
            },
        )
        .unwrap();
        if registered {
            vm.register_external(
                id(&script, 1),
                1,
                &[Parameter::Value(DataType::String); 2],
                DataType::Void,
            )
            .unwrap();
        } else {
            vm.default_external_zero(Some(1));
        }
        let mut host = App {
            calls: 0,
            remaining: usize::MAX,
        };
        let err = vm.call(&mut host, id(&script, 0), vec![]).unwrap_err();
        assert_eq!(err.fault.kind, FaultKind::Limit(LimitKind::Strings));
        assert_eq!((host.calls, host.remaining), (1, 0));
        assert_eq!((vm.stack_len(), vm.call_depth()), (0, 0));
        vm.push_string(b"12345678").unwrap();
        assert_eq!(vm.pop_string(&mut NoHost).unwrap(), b"12345678");
    }
    let script = string_packet_script(3);
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits {
            string_bytes: 12,
            ..Limits::default()
        },
    )
    .unwrap();
    vm.default_external_zero(Some(1));
    let mut host = App {
        calls: 0,
        remaining: usize::MAX,
    };
    assert_eq!(
        vm.call(&mut host, id(&script, 0), vec![])
            .unwrap_err()
            .fault
            .kind,
        FaultKind::Limit(LimitKind::Strings)
    );
    assert_eq!(host.calls, 0);
    vm.push_string(b"12345678").unwrap();
}

#[test]
fn borrowed_callback_arguments_are_private_to_each_nested_call_and_reused() {
    struct App {
        depth: usize,
        calls: usize,
    }
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            self.calls += 1;
            let [
                Argument::Value(Value::Bytes(a)),
                Argument::Value(Value::Bytes(b)),
            ] = call.arguments
            else {
                panic!("two strings")
            };
            assert_eq!((a.as_slice(), b.as_slice()), (&b"four"[..], &b"four"[..]));
            let taken = std::mem::take(a);
            if self.depth < 3 {
                self.depth += 1;
                let function = cx.script().find_name(b"F").unwrap().id();
                cx.call(self, function, Vec::new())?;
                self.depth -= 1;
            }
            // The nested calls used their own buffers.
            assert!(a.is_empty());
            assert_eq!(
                (taken.as_slice(), b.as_slice()),
                (&b"four"[..], &b"four"[..])
            );
            Ok(HostReturn::Void)
        }
    }
    let script = string_packet_script(2);
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.register_external(
        id(&script, 1),
        1,
        &[Parameter::Value(DataType::String); 2],
        DataType::Void,
    )
    .unwrap();
    let mut host = App { depth: 0, calls: 0 };
    for round in 1..=3 {
        vm.call(&mut host, id(&script, 0), Vec::new()).unwrap();
        assert_eq!(host.calls, 4 * round);
        assert_eq!((vm.stack_len(), vm.call_depth()), (0, 0));
    }
}

#[test]
fn owned_temporary_references_can_be_popped_and_requeued_without_fake_symbols() {
    let script = program(
        vec![sym(b"F", 5, 0, 1, 0, &0u32.to_le_bytes(), -1)],
        vec![60],
    );
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits {
            string_bytes: 4,
            ..Limits::default()
        },
    )
    .unwrap();
    vm.push_string(b"a\0bc").unwrap();
    assert!(vm.top_is_reference().unwrap());
    let temporary = vm.pop_reference().unwrap();
    assert!(matches!(&temporary,StackReference::Temporary(v) if v==b"a\0bc"));
    vm.push_stack_reference(temporary).unwrap();
    assert_eq!(vm.pop_string(&mut NoHost).unwrap(), b"a\0bc");
}

#[test]
fn host_depth_is_terminal_even_if_nested_error_is_swallowed() {
    let mut code = Vec::new();
    op(&mut code, 62, 1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 1, 0, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 0, 9, 0, &u32::MAX.to_le_bytes(), -1),
        ],
        code,
    );
    struct App {
        f: SymbolId,
        calls: usize,
        errors: usize,
    }
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            self.calls += 1;
            let _ = cx.call(self, self.f, vec![]);
            Ok(HostReturn::Void)
        }
        fn exception(
            &mut self,
            _: &mut HostContext<'_, '_>,
            _: &VmError<Self::Error>,
        ) -> VmResult<Recovery, Self::Error> {
            self.errors += 1;
            Ok(Recovery::Continue)
        }
    }
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits {
            host_depth: 2,
            ..Limits::default()
        },
    )
    .unwrap();
    vm.register_external(id(&script, 1), 0, &[], DataType::Void)
        .unwrap();
    let mut host = App {
        f: id(&script, 0),
        calls: 0,
        errors: 0,
    };
    let err = vm.call(&mut host, id(&script, 0), vec![]).unwrap_err();
    assert_eq!(err.fault.kind, FaultKind::Limit(LimitKind::HostDepth));
    assert_eq!((host.calls, host.errors), (2, 0));
    assert_eq!((vm.stack_len(), vm.call_depth()), (0, 0));
}

#[test]
fn nested_calls_cannot_take_values_below_the_current_frame_floor() {
    let mut code = Vec::new();
    op(&mut code, 61, 6);
    code.push(60);
    op(&mut code, 64, 5);
    code.push(60);
    let script = program(
        vec![
            sym(b"OUTER", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"INNER", 5, 1, 3, 2, &6u32.to_le_bytes(), -1),
            sym(b"ARG", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
        ],
        code,
    );
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.push(Value::Int(123)).unwrap();
    assert_eq!(
        vm.call(&mut NoHost, id(&script, 0), vec![])
            .unwrap_err()
            .fault
            .kind,
        FaultKind::StackUnderflow
    );
    assert_eq!(vm.pop_int(&mut NoHost).unwrap(), 123);
    assert_eq!((vm.call_depth(), vm.stack_len()), (0, 0));
}

#[test]
fn discarding_a_return_does_not_copy_its_referenced_string() {
    let mut code = Vec::new();
    op(&mut code, 65, 1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 3, &0u32.to_le_bytes(), -1),
            sym(b"S", 3, 1, 0, 0, b"large\n", -1),
        ],
        code,
    );
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits {
            string_bytes: 5,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(
        vm.call(&mut NoHost, id(&script, 0), vec![])
            .unwrap_err()
            .fault
            .kind,
        FaultKind::Limit(LimitKind::Strings)
    );
    vm.call_discard(&mut NoHost, id(&script, 0), vec![])
        .unwrap();
    assert_eq!(vm.stack_len(), 0);
}

#[test]
fn recursive_local_snapshots_restore_grown_storage_before_return_resolution() {
    let mut code = Vec::new();
    op(&mut code, 62, 2);
    op(&mut code, 65, 1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"F.LOCAL", 2, 1, 0, 0, &0u32.to_le_bytes(), 0),
            sym(b"EXT", 5, 0, 9, 0, &u32::MAX.to_le_bytes(), -1),
        ],
        code,
    );
    struct App {
        f: SymbolId,
        local: SymbolId,
        depth: usize,
        nested: Option<i32>,
    }
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            self.depth += 1;
            let result = if self.depth == 1 {
                cx.vm().set_global(self.local, 0, Value::Int(10))?;
                let value = cx.call(self, self.f, vec![])?;
                self.nested = Some(value.unwrap().as_int()?);
                Ok(())
            } else {
                cx.vm().set_global(self.local, 0, Value::Int(20))?;
                cx.vm().grow(self.local, 1)?;
                cx.vm().set_global(self.local, 1, Value::Int(99))
            };
            self.depth -= 1;
            result?;
            Ok(HostReturn::Void)
        }
    }
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits {
            snapshot_cells: 2,
            ..Limits::default()
        },
    )
    .unwrap();
    let cells = vm.state().cell_count();
    vm.register_external(id(&script, 2), 0, &[], DataType::Void)
        .unwrap();
    vm.set_recursive_locals(id(&script, 0), true).unwrap();
    let mut host = App {
        f: id(&script, 0),
        local: id(&script, 1),
        depth: 0,
        nested: None,
    };
    assert_eq!(
        vm.call(&mut host, id(&script, 0), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        10
    );
    assert_eq!(host.nested, Some(20));
    assert_eq!(vm.state().runtime_count(id(&script, 1)).unwrap(), 1);
    assert_eq!(vm.state().cell_count(), cells);
}

#[test]
fn overrides_default_function_values_and_raw_stack_routes_are_distinct() {
    let mut code = Vec::new();
    op(&mut code, 61, 6);
    code.push(60);
    op(&mut code, 64, 5);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"TARGET", 5, 0, 3, 2, &6u32.to_le_bytes(), -1),
        ],
        code,
    );
    struct App;
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            match call.kind {
                CallKind::Override => Ok(HostReturn::Value(Value::Int(41))),
                CallKind::RawOverride => {
                    cx.push(Value::Int(77))?;
                    Ok(HostReturn::StackHandled)
                }
                CallKind::RawDefault => {
                    assert_eq!(cx.pop_int(self)?, 42);
                    cx.push(Value::Function(88))?;
                    Ok(HostReturn::StackHandled)
                }
                CallKind::External => {
                    let [Argument::Value(v)] = call.arguments else {
                        panic!()
                    };
                    Ok(HostReturn::Value(Value::Int(v.as_int()? + 1)))
                }
                _ => panic!(),
            }
        }
    }
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.override_function(id(&script, 1), 0, &[], DataType::Int)
        .unwrap();
    assert_eq!(
        vm.call(&mut App, id(&script, 0), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        41
    );
    assert_eq!(
        vm.call(&mut App, id(&script, 1), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        5
    );
    vm.override_raw(id(&script, 1), 0).unwrap();
    assert_eq!(
        vm.call(&mut App, id(&script, 0), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        77
    );
    let mut code = Vec::new();
    op(&mut code, 64, 42);
    op(&mut code, 62, 1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 5, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 1, 11, 5, &u32::MAX.to_le_bytes(), -1),
            sym(b"ARG", 5, 1, 0, 0, &0u32.to_le_bytes(), -1),
        ],
        code,
    );
    for mode in 0..3 {
        let mut vm = Vm::from_script(
            &script,
            DecodeLimits::default(),
            Policy::default(),
            Limits::default(),
        )
        .unwrap();
        match mode {
            0 => vm.default_external_zero(None),
            1 => vm.default_external_raw(0),
            _ => vm
                .register_external(
                    id(&script, 1),
                    0,
                    &[Parameter::Value(DataType::Function)],
                    DataType::Function,
                )
                .unwrap(),
        }
        assert_eq!(
            vm.call(&mut App, id(&script, 0), vec![])
                .unwrap()
                .unwrap()
                .as_int()
                .unwrap(),
            [0, 88, 43][mode]
        );
        assert_eq!(vm.stack_len(), 0);
    }
}

#[test]
fn scalar_traps_replace_access_but_indexed_pushes_bypass_them() {
    let mut code = Vec::new();
    op(&mut code, 65, 2);
    code.push(60);
    code.push(245);
    word(&mut code, 2);
    code.extend([0, 60]);
    let script = program(
        vec![
            sym(b"SCALAR", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"INDEXED", 5, 0, 3, 2, &6u32.to_le_bytes(), -1),
            sym(b"X", 2, 1, 0, 0, &3u32.to_le_bytes(), -1),
        ],
        code,
    );
    struct App(usize);
    impl Host for App {
        type Error = Infallible;
        fn access_trap(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            r: Reference,
        ) -> VmResult<Trap, Self::Error> {
            self.0 += 1;
            assert_eq!(r.index(), 0);
            cx.push(Value::Int(9))?;
            Ok(Trap::Handled)
        }
    }
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.set_access_trap(id(&script, 2), true).unwrap();
    let mut host = App(0);
    assert_eq!(
        vm.call(&mut host, id(&script, 0), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        9
    );
    assert_eq!(
        vm.call(&mut host, id(&script, 1), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        3
    );
    assert_eq!(host.0, 1);
}

#[test]
fn host_error_sources_and_external_frames_survive_recovery_or_propagation() {
    #[derive(Debug)]
    struct HostFailure;
    impl std::fmt::Display for HostFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("host failed")
        }
    }
    impl std::error::Error for HostFailure {}
    struct App {
        recover: bool,
        errors: usize,
    }
    impl Host for App {
        type Error = HostFailure;
        fn call(
            &mut self,
            _: &mut HostContext<'_, '_>,
            _: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            Err(VmError::host(HostFailure))
        }
        fn exception(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            e: &VmError<Self::Error>,
        ) -> VmResult<Recovery, Self::Error> {
            self.errors += 1;
            assert!(e.host_source().is_some());
            assert_eq!(e.frames.len(), 2);
            if self.recover {
                Ok(cx.vm().lenient_recovery(e)?)
            } else {
                Ok(Recovery::Fail)
            }
        }
    }
    let mut code = Vec::new();
    op(&mut code, 62, 1);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 0, 11, 2, &u32::MAX.to_le_bytes(), -1),
        ],
        code,
    );
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.register_external(id(&script, 1), 0, &[], DataType::Int)
        .unwrap();
    let mut host = App {
        recover: false,
        errors: 0,
    };
    let error = vm.call(&mut host, id(&script, 0), vec![]).unwrap_err();
    assert_eq!(error.host_source().unwrap().to_string(), "host failed");
    assert_eq!(error.pc, Some(0));
    assert_eq!(error.frames[0].symbol, id(&script, 1));
    assert_eq!((vm.call_depth(), vm.stack_len()), (0, 0));
    host.recover = true;
    assert_eq!(
        vm.call(&mut host, id(&script, 0), vec![])
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        0
    );
    assert_eq!(host.errors, 2);
}

#[test]
fn member_setter_values_stay_charged_during_reentry_and_binding_caps_are_shared() {
    let script = program(
        vec![
            sym(b"C", 4, 0, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"C.S", 3, 1, 4, 0, &[], 0),
            sym(b"I", 7, 0, 1, 0, &0u32.to_le_bytes(), 0),
            sym(b"EXT", 5, 0, 9, 0, &u32::MAX.to_le_bytes(), -1),
        ],
        vec![60],
    );
    struct App;
    impl Host for App {
        type Error = Infallible;
        fn set_member(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: HostKey,
            _: MemberKey,
            _: usize,
            v: Value,
        ) -> VmResult<(), Self::Error> {
            assert_eq!(v.as_bytes()?, b"four");
            assert_eq!(cx.string_limit(), 0);
            cx.vm().push_string(b"x")?;
            Ok(())
        }
    }
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits {
            string_bytes: 4,
            bindings: 2,
            ..Limits::default()
        },
    )
    .unwrap();
    let specs = [MemberSpec {
        name: b"C.S",
        kind: MemberType::String,
        capacity: 1,
        key: 0,
    }];
    let class = vm.register_class(id(&script, 0), &specs).unwrap();
    assert_eq!(
        vm.register_external(id(&script, 3), 0, &[], DataType::Void)
            .unwrap_err()
            .kind,
        FaultKind::Limit(LimitKind::Bindings)
    );
    let instance = vm.allocate_host(id(&script, 2), class, HostKey(0)).unwrap();
    let reference = vm.reference(id(&script, 1), 0, Some(instance)).unwrap();
    assert_eq!(
        vm.write_reference(&mut App, reference, Value::Bytes(b"four".to_vec()))
            .unwrap_err()
            .fault
            .kind,
        FaultKind::Limit(LimitKind::Strings)
    );
    vm.push_string(b"four").unwrap();
    assert_eq!(
        vm.register_class(id(&script, 0), &[specs[0]; 3])
            .unwrap_err()
            .kind,
        FaultKind::Limit(LimitKind::Bindings)
    );
    assert_eq!(
        vm.state().registered_class(id(&script, 0)).unwrap(),
        Some(class)
    );
}

#[test]
fn opaque_members_use_exact_ids_for_unnamed_and_duplicate_names() {
    let mut unnamed = sym(b"", 2, 1, 4, 0, &[], 0);
    unnamed[..4].copy_from_slice(&0u32.to_le_bytes());
    unnamed.remove(4);
    let script = program(
        vec![
            sym(b"C", 4, 0, 0, 0, &0u32.to_le_bytes(), -1),
            unnamed,
            sym(b"SAME", 2, 1, 4, 0, &[], 0),
            sym(b"SAME", 3, 1, 4, 0, &[], 0),
            sym(b"I", 7, 0, 1, 0, &0u32.to_le_bytes(), 0),
        ],
        vec![60],
    );
    let mut state = RuntimeState::new(&script, Limits::default()).unwrap();
    let class = state.register_opaque(id(&script, 0)).unwrap();
    let instance = state.allocate_opaque(id(&script, 4), class).unwrap();
    for index in [1, 2] {
        state
            .set_opaque_member(
                instance,
                id(&script, index),
                0,
                Value::Int(index as i32 * 10),
            )
            .unwrap();
    }
    state
        .set_opaque_member(
            instance,
            id(&script, 3),
            0,
            Value::Bytes(b"unique".to_vec()),
        )
        .unwrap();
    assert_eq!(
        state
            .opaque_member(instance, id(&script, 1), 0)
            .unwrap()
            .as_int()
            .unwrap(),
        10
    );
    assert_eq!(
        state
            .opaque_member(instance, id(&script, 2), 0)
            .unwrap()
            .as_int()
            .unwrap(),
        20
    );
    assert_eq!(
        state
            .opaque_member(instance, id(&script, 3), 0)
            .unwrap()
            .as_bytes()
            .unwrap(),
        b"unique"
    );
    assert_eq!(
        state
            .bound_members(class)
            .unwrap()
            .iter()
            .map(|m| m.symbol)
            .collect::<Vec<_>>(),
        vec![id(&script, 1), id(&script, 2), id(&script, 3)]
    );
    let mut short = RuntimeState::new(
        &script,
        Limits {
            bindings: 3,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(
        short.register_opaque(id(&script, 0)).unwrap_err().kind,
        FaultKind::Limit(LimitKind::Bindings)
    );
    assert_eq!(short.registered_class(id(&script, 0)).unwrap(), None);
}

#[test]
fn wire_faults_keep_dat_provenance_and_host_errors_keep_their_original_source() {
    let fault = Fault::from(zenkit::Error::new(
        zenkit::ErrorKind::UnexpectedEof,
        123,
        "synthetic DAT",
    ));
    let wire = fault.wire_source().unwrap();
    assert_eq!(
        (wire.kind, wire.offset, wire.context),
        (zenkit::ErrorKind::UnexpectedEof, Some(123), "synthetic DAT")
    );
    let source = std::error::Error::source(&fault).unwrap();
    assert_eq!(
        source.to_string(),
        "UnexpectedEof: synthetic DAT at byte 123"
    );
    let error = VmError::host(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "host I/O",
    ));
    assert_eq!(
        error.host_source().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        std::error::Error::source(&error).unwrap().to_string(),
        "host I/O"
    );
    assert_eq!(error.pc, None);
}

#[test]
fn opaque_non_scalar_metadata_registers_without_inventing_accessible_values() {
    let mut symbols = vec![sym(b"C", 4, 0, 0, 0, &0u32.to_le_bytes(), -1)];
    for ty in 0..8 {
        symbols.push(sym(format!("C.M{ty}").as_bytes(), ty, 2, 4, 0, &[], 0));
    }
    symbols.push(sym(b"I", 7, 0, 1, 0, &0u32.to_le_bytes(), 0));
    let script = program(symbols, vec![60]);
    let mut vm = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    let before = vm.state().cell_count();
    let class = vm.register_opaque(id(&script, 0)).unwrap();
    let instance = vm.allocate_opaque(id(&script, 9), class).unwrap();
    assert_eq!(vm.state().cell_count(), before + 9);
    assert_eq!(vm.state().bound_members(class).unwrap().len(), 8);
    for (raw, ty) in [
        (0, DataType::Void),
        (4, DataType::Class),
        (6, DataType::Prototype),
        (7, DataType::Instance),
    ] {
        let symbol = id(&script, raw + 1);
        let member = vm
            .state()
            .bound_members(class)
            .unwrap()
            .iter()
            .find(|m| m.symbol == symbol)
            .unwrap();
        assert_eq!((member.kind, member.count), (MemberType::NonScalar(ty), 2));
        assert_eq!(
            vm.state()
                .opaque_member(instance, symbol, 0)
                .unwrap_err()
                .kind,
            FaultKind::WrongType
        );
        assert_eq!(
            vm.set_opaque_member(instance, symbol, 0, Value::Int(9))
                .unwrap_err()
                .kind,
            FaultKind::WrongType
        );
        let reference = vm.reference(symbol, 0, Some(instance)).unwrap();
        assert_eq!(
            vm.read_reference(&mut NoHost, reference)
                .unwrap_err()
                .fault
                .kind,
            FaultKind::WrongType
        );
    }
    let mut fresh = RuntimeState::new(&script, Limits::default()).unwrap();
    assert_eq!(
        fresh
            .register_class(
                id(&script, 0),
                &[MemberSpec {
                    name: b"C.M2",
                    kind: MemberType::NonScalar(DataType::Int),
                    capacity: 2,
                    key: 0
                }]
            )
            .unwrap_err()
            .kind,
        FaultKind::Signature
    );
    assert_eq!(fresh.registered_class(id(&script, 0)).unwrap(), None);
}

#[test]
fn global_references_are_script_relative_while_captured_instances_are_runtime_owned() {
    let script = program(
        vec![
            sym(b"GLOBAL", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"C", 4, 0, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"I", 7, 0, 1, 0, &0u32.to_le_bytes(), 1),
        ],
        vec![60],
    );
    let mut a = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    let mut b = Vm::from_script(
        &script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    let reference = a.reference(id(&script, 0), 0, None).unwrap();
    b.set_global(id(&script, 0), 0, Value::Int(19)).unwrap();
    assert_eq!(
        b.read_reference(&mut NoHost, reference)
            .unwrap()
            .as_int()
            .unwrap(),
        19
    );
    let class = a.register_opaque(id(&script, 1)).unwrap();
    let instance = a.allocate_opaque(id(&script, 2), class).unwrap();
    let captured = a.reference(id(&script, 0), 0, Some(instance)).unwrap();
    assert_eq!(
        b.push_ref(captured).unwrap_err().kind,
        FaultKind::InvalidHandle
    );
    assert_eq!(
        b.read_reference(&mut NoHost, captured)
            .unwrap_err()
            .fault
            .kind,
        FaultKind::InvalidHandle
    );
    assert_eq!(
        b.write_reference(&mut NoHost, captured, Value::Int(1))
            .unwrap_err()
            .fault
            .kind,
        FaultKind::InvalidHandle
    );
    println!(
        "Fault={} VmError<Infallible>={} VmError<io::Error>={}",
        std::mem::size_of::<Fault>(),
        std::mem::size_of::<VmError<Infallible>>(),
        std::mem::size_of::<VmError<std::io::Error>>()
    );
}

#[test]
fn execution_follows_host_moves_of_the_program_counter() {
    // 0: BE EXT; 5: PUSHI 1; 10: RSR; 11: PUSHI 2; 16: PUSHI 3; 21: RSR
    // 22: G: PUSHI 0; PUSHI 1; DIV; PUSHI 4; RSR; 39: PUSHI 9; RSR
    let mut code = Vec::new();
    op(&mut code, 62, 1);
    op(&mut code, 64, 1);
    code.push(60);
    op(&mut code, 64, 2);
    op(&mut code, 64, 3);
    code.push(60);
    op(&mut code, 64, 0);
    op(&mut code, 64, 1);
    code.push(3);
    op(&mut code, 64, 4);
    code.push(60);
    op(&mut code, 64, 9);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 0, 9, 0, &u32::MAX.to_le_bytes(), -1),
            sym(b"G", 5, 0, 3, 2, &22u32.to_le_bytes(), -1),
        ],
        code,
    );
    struct Mover(Option<u32>);
    impl Host for Mover {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            if let Some(pc) = self.0 {
                cx.vm().jump(pc)?;
            }
            Ok(HostReturn::Void)
        }
        fn exception(
            &mut self,
            _: &mut HostContext<'_, '_>,
            _: &VmError<Self::Error>,
        ) -> VmResult<Recovery, Self::Error> {
            Ok(Recovery::Jump(39))
        }
    }
    let mut vm = Vm::new(
        script.validate_code(DecodeLimits::default()).unwrap(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap();
    vm.default_external_raw(7);
    let run = |vm: &mut Vm<'_>, host: &mut Mover, f: u32| {
        vm.call(host, id(&script, f), Vec::new())
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap()
    };
    assert_eq!(run(&mut vm, &mut Mover(None), 0), 1);
    // An unframed external continues after its own width from the moved PC.
    assert_eq!(run(&mut vm, &mut Mover(Some(11)), 0), 3);
    assert_eq!(run(&mut vm, &mut Mover(None), 0), 1);
    // A recovery jump continues at its target.
    assert_eq!(run(&mut vm, &mut Mover(None), 2), 9);
    // Continuing past a one-byte instruction lands inside PUSHI 2.
    let e = vm
        .call(&mut Mover(Some(10)), id(&script, 0), Vec::new())
        .unwrap_err();
    assert_eq!(
        e.fault.kind,
        FaultKind::Wire(zenkit::ErrorKind::InvalidData)
    );
    assert_eq!((vm.call_depth(), vm.stack_len()), (0, 0));
}

#[test]
fn frame_room_faults_precede_a_callee_return_signature_fault() {
    // G: BL F; RSR.  F declares a return value of type void, an invalid signature.
    let mut code = Vec::new();
    op(&mut code, 61, 6);
    code.push(60);
    code.push(60);
    let symbols = |params: u32| {
        let mut v = vec![
            sym(b"G", 5, 0, 1, 0, &0u32.to_le_bytes(), -1),
            sym(b"F", 5, params, 3, 0, &6u32.to_le_bytes(), -1),
        ];
        if params == 1 {
            v.push(sym(b"F.X", 2, 1, 0, 0, &0u32.to_le_bytes(), -1));
        }
        v
    };
    let run = |params: u32, frames: usize| {
        let script = program(symbols(params), code.clone());
        let mut vm = Vm::new(
            script.validate_code(DecodeLimits::default()).unwrap(),
            Policy::default(),
            Limits {
                frames,
                ..Limits::default()
            },
        )
        .unwrap();
        vm.call(&mut NoHost, id(&script, 0), Vec::new())
            .unwrap_err()
            .fault
            .kind
    };
    assert_eq!(run(0, 4), FaultKind::Signature);
    assert_eq!(run(0, 1), FaultKind::Limit(LimitKind::Frames));
    assert_eq!(run(1, 4), FaultKind::StackUnderflow);
}

#[test]
fn unobserved_default_externals_check_string_arguments_without_keeping_them() {
    // F: PUSHV S; BE EXT; PUSHV S; BE EXT; PUSHI 7; RSR
    let mut code = Vec::new();
    for _ in 0..2 {
        op(&mut code, 65, 3);
        op(&mut code, 62, 1);
    }
    op(&mut code, 64, 7);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 1, 11, 2, &u32::MAX.to_le_bytes(), -1),
            sym(b"EXT.TEXT", 3, 1, 0, 0, b"\n", -1),
            sym(b"S", 3, 1, 0, 0, b"0123456789\n", -1),
        ],
        code,
    );
    let run = |string_bytes: usize| {
        let mut vm = Vm::new(
            script.validate_code(DecodeLimits::default()).unwrap(),
            Policy::default(),
            Limits {
                string_bytes,
                ..Limits::default()
            },
        )
        .unwrap();
        vm.default_external_zero(None);
        let result = vm
            .call(&mut NoHost, id(&script, 0), Vec::new())
            .map(|v| v.unwrap().as_int().unwrap())
            .map_err(|e| e.fault.kind);
        (result, vm.stack_len(), vm.state().string_bytes())
    };
    assert_eq!(run(1024), (Ok(7), 0, 10));
    // The copy a kept argument would need does not fit beside the global.
    assert_eq!(run(15), (Err(FaultKind::Limit(LimitKind::Strings)), 0, 10));
}

fn vm_of(script: &Script) -> Vm<'_> {
    Vm::from_script(
        script,
        DecodeLimits::default(),
        Policy::default(),
        Limits::default(),
    )
    .unwrap()
}

#[test]
fn int_pops_take_an_instance_as_its_symbol_index_only_when_enabled() {
    // F: PUSHVI I; RSR (F returns int; I is an instance)
    // P: PUSHVI I; BL G; RSR.  E: PUSHVI I; BE EXT; RSR
    // G(var int X): X = arg; return X
    let mut code = Vec::new();
    op(&mut code, 67, 2);
    code.push(60);
    op(&mut code, 67, 2);
    op(&mut code, 61, 28);
    code.push(60);
    op(&mut code, 67, 2);
    op(&mut code, 62, 7);
    code.push(60);
    op(&mut code, 65, 6);
    code.push(9);
    op(&mut code, 65, 6);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"C", 4, 0, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"I", 7, 0, 1, 0, &5u32.to_le_bytes(), 1),
            sym(b"P", 5, 0, 3, 2, &6u32.to_le_bytes(), -1),
            sym(b"E", 5, 0, 3, 2, &17u32.to_le_bytes(), -1),
            sym(b"G", 5, 1, 3, 2, &28u32.to_le_bytes(), -1),
            sym(b"G.X", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 1, 11, 2, &u32::MAX.to_le_bytes(), -1),
            sym(b"EXT.V", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
        ],
        code,
    );
    struct Echo;
    impl Host for Echo {
        type Error = Infallible;
        fn call(
            &mut self,
            _: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            let [Argument::Value(v)] = call.arguments else {
                panic!()
            };
            Ok(HostReturn::Value(Value::Int(v.as_int()?)))
        }
    }
    let mut vm = vm_of(&script);
    vm.register_external(
        id(&script, 7),
        0,
        &[Parameter::Value(DataType::Int)],
        DataType::Int,
    )
    .unwrap();
    // As a result, as an integer parameter and as a typed external's argument.
    let run = |vm: &mut Vm<'_>| {
        let [f, p, e] = [0, 3, 4].map(|f| {
            vm.call(&mut Echo, id(&script, f), Vec::new())
                .map(|v| v.unwrap().as_int().unwrap())
                .map_err(|e| e.fault.kind)
        });
        assert_eq!((p, e), (f, f));
        f
    };
    assert_eq!(run(&mut vm), Err(FaultKind::WrongType));
    vm.set_int_pops_accept_instances(true);
    assert_eq!(run(&mut vm), Ok(0));
    let class = vm.register_opaque(id(&script, 1)).unwrap();
    vm.allocate_opaque(id(&script, 2), class).unwrap();
    assert_eq!(run(&mut vm), Ok(2));
    // An unbound instance has no symbol index.
    let transient = vm.allocate_transient(HostKey(1)).unwrap();
    vm.push(Value::Instance(Some(transient))).unwrap();
    assert_eq!(vm.pop_int(&mut NoHost).unwrap(), 0);
    vm.set_int_pops_accept_instances(false);
    assert_eq!(run(&mut vm), Err(FaultKind::WrongType));
}

/// F: PUSHI 7; BL G; RSR.  G(var int X): X = arg; return X + 1.
/// CALL(var int ID): PUSHI 0; RSR (only ever overridden).  EXT(var int): external.
/// HELD: a function variable.
fn dispatch_script() -> Script {
    let mut code = Vec::new();
    op(&mut code, 64, 7);
    op(&mut code, 61, 11);
    code.push(60);
    // 11: G
    op(&mut code, 65, 2);
    code.push(9);
    op(&mut code, 65, 2);
    op(&mut code, 64, 1);
    code.extend([0, 60]);
    // 29: CALL
    op(&mut code, 64, 0);
    code.push(60);
    program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"G", 5, 1, 3, 2, &11u32.to_le_bytes(), -1),
            sym(b"G.X", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"CALL", 5, 1, 3, 2, &29u32.to_le_bytes(), -1),
            sym(b"CALL.ID", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 1, 11, 2, &u32::MAX.to_le_bytes(), -1),
            sym(b"EXT.V", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"HELD", 5, 1, 0, 0, &0u32.to_le_bytes(), -1),
        ],
        code,
    )
}

#[test]
fn raw_overrides_may_hand_a_script_call_back_to_its_bytecode() {
    let script = dispatch_script();
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Decline,
        Handle,
        DeclineAfterPop,
    }
    struct App(Mode, usize);
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            assert_eq!(call.kind, CallKind::RawOverride);
            self.1 += 1;
            match self.0 {
                Mode::Decline => Ok(HostReturn::Bytecode),
                Mode::Handle => {
                    let v = cx.pop_int(self)?;
                    cx.push(Value::Int(v * 10))?;
                    Ok(HostReturn::StackHandled)
                }
                Mode::DeclineAfterPop => {
                    cx.pop_int(self)?;
                    Ok(HostReturn::Bytecode)
                }
            }
        }
    }
    let mut vm = vm_of(&script);
    let (f, g) = (id(&script, 0), id(&script, 1));
    vm.override_raw_or_bytecode(g, 3).unwrap();
    let run = |vm: &mut Vm<'_>, mode| {
        let mut host = App(mode, 0);
        let r = vm
            .call(&mut host, f, Vec::new())
            .map(|v| v.unwrap().as_int().unwrap())
            .map_err(|e| e.fault.kind);
        assert_eq!(vm.stack_len(), 0);
        (r, host.1)
    };
    assert_eq!(run(&mut vm, Mode::Decline), (Ok(8), 1));
    assert_eq!(run(&mut vm, Mode::Handle), (Ok(70), 1));
    // Declining after changing the stack is refused.
    assert_eq!(
        run(&mut vm, Mode::DeclineAfterPop),
        (Err(FaultKind::InvalidReturn), 1)
    );
    // The same choice applies to a call dispatched from the stack.
    for (mode, expected) in [(Mode::Decline, 8), (Mode::Handle, 70)] {
        vm.push(Value::Int(7)).unwrap();
        vm.invoke_from_stack(&mut App(mode, 0), g).unwrap();
        assert_eq!(vm.pop_int(&mut NoHost).unwrap(), expected);
        assert_eq!(vm.stack_len(), 0);
    }
    // Other raw bindings still refuse the hand-back.
    vm.override_raw(g, 3).unwrap();
    assert_eq!(
        run(&mut vm, Mode::Decline),
        (Err(FaultKind::InvalidReturn), 1)
    );
}

#[test]
fn stack_invocation_dispatches_like_a_script_call_and_call_from_stack_runs_bytecode() {
    let script = dispatch_script();
    let (f, g, call, ext) = (
        id(&script, 0),
        id(&script, 1),
        id(&script, 3),
        id(&script, 5),
    );
    const BY_ID: u32 = 1;
    struct App;
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            call: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            match (call.kind, call.binding) {
                // Call by symbol index with the remaining arguments on the stack.
                (CallKind::RawOverride, BY_ID) => {
                    let index = cx.pop_int(self)?;
                    let Some(target) = cx.script().symbol(index as u32).map(|s| s.id()) else {
                        cx.push(Value::Int(0))?;
                        return Err(Fault::new(FaultKind::InvalidHandle).into());
                    };
                    cx.vm().invoke_from_stack(self, target)?;
                    Ok(HostReturn::StackHandled)
                }
                (CallKind::Override, _) => {
                    let [Argument::Value(v)] = call.arguments else {
                        panic!()
                    };
                    Ok(HostReturn::Value(Value::Int(v.as_int()? * 100)))
                }
                (CallKind::External, _) => {
                    let [Argument::Value(v)] = call.arguments else {
                        panic!()
                    };
                    Ok(HostReturn::Value(Value::Int(v.as_int()? * 2)))
                }
                _ => panic!(),
            }
        }
    }
    let mut vm = vm_of(&script);
    let invoke = |vm: &mut Vm<'_>, target: SymbolId| {
        vm.push(Value::Int(7)).unwrap();
        vm.invoke_from_stack(&mut App, target).unwrap();
        let v = vm.pop_int(&mut NoHost).unwrap();
        assert_eq!((vm.stack_len(), vm.call_depth()), (0, 0));
        v
    };
    // Bytecode, then a missing external, a registered one and an override.
    assert_eq!(invoke(&mut vm, g), 8);
    vm.push(Value::Int(7)).unwrap();
    let e = vm.invoke_from_stack(&mut App, ext).unwrap_err();
    assert_eq!(e.fault.kind, FaultKind::MissingExternal);
    assert_eq!(vm.stack_len(), 0);
    vm.register_external(ext, 0, &[Parameter::Value(DataType::Int)], DataType::Int)
        .unwrap();
    assert_eq!(invoke(&mut vm, ext), 14);
    vm.override_function(g, 0, &[Parameter::Value(DataType::Int)], DataType::Int)
        .unwrap();
    assert_eq!(invoke(&mut vm, g), 700);
    // call_from_stack always runs the bytecode.
    vm.push(Value::Int(7)).unwrap();
    vm.call_from_stack(&mut App, g).unwrap();
    assert_eq!(vm.pop_int(&mut NoHost).unwrap(), 8);
    // Reentrant: a raw override of CALL dispatches by symbol index.
    vm.override_raw(call, BY_ID).unwrap();
    vm.push(Value::Int(7)).unwrap();
    vm.push(Value::Int(5)).unwrap();
    vm.invoke_from_stack(&mut App, call).unwrap();
    assert_eq!(vm.pop_int(&mut NoHost).unwrap(), 14);
    vm.push(Value::Int(9)).unwrap();
    vm.push(Value::Int(1)).unwrap();
    vm.invoke_from_stack(&mut App, call).unwrap();
    assert_eq!(vm.pop_int(&mut NoHost).unwrap(), 900);
    // A callback that fails part way leaves neither its argument nor a result behind;
    // the 7 below them is not its own.
    vm.push(Value::Int(7)).unwrap();
    vm.push(Value::Int(-1)).unwrap();
    let e = vm.invoke_from_stack(&mut App, call).unwrap_err();
    assert_eq!(e.fault.kind, FaultKind::InvalidHandle);
    assert_eq!((vm.stack_len(), vm.call_depth()), (1, 0));
    vm.pop_int(&mut NoHost).unwrap();
    // A function variable is not run, whatever it holds.
    let held = id(&script, 7);
    vm.set_global(held, 0, Value::Function(1)).unwrap();
    let e = vm.invoke_from_stack(&mut App, held).unwrap_err();
    assert_eq!(e.fault.kind, FaultKind::WrongType);
    // A script call reaches the same override.
    assert_eq!(
        vm.call(&mut App, f, Vec::new())
            .unwrap()
            .unwrap()
            .as_int()
            .unwrap(),
        700
    );
}

#[test]
fn raw_callbacks_and_traps_continue_the_script_exactly_where_they_ask() {
    // F: 0 BL SKIP; 5 PUSHI 1; 10 RSR; 11 PUSHI 2; 16 RSR
    // SKIP: 17 RSR.  H: 18 PUSHV T; 23 PUSHI 3; 28 RSR; 29 RSR
    // K: 30 BE EXT; 35 RSR; 36 PUSHI 5; 41 RSR
    let mut code = Vec::new();
    op(&mut code, 61, 17);
    op(&mut code, 64, 1);
    code.push(60);
    op(&mut code, 64, 2);
    code.extend([60, 60]);
    op(&mut code, 65, 4);
    op(&mut code, 64, 3);
    code.extend([60, 60]);
    op(&mut code, 62, 5);
    code.push(60);
    op(&mut code, 64, 5);
    code.push(60);
    let script = program(
        vec![
            sym(b"F", 5, 0, 3, 2, &0u32.to_le_bytes(), -1),
            sym(b"SKIP", 5, 0, 1, 0, &17u32.to_le_bytes(), -1),
            sym(b"H", 5, 0, 3, 2, &18u32.to_le_bytes(), -1),
            sym(b"K", 5, 0, 3, 2, &30u32.to_le_bytes(), -1),
            sym(b"T", 2, 1, 0, 0, &0u32.to_le_bytes(), -1),
            sym(b"EXT", 5, 0, 11, 2, &u32::MAX.to_le_bytes(), -1),
        ],
        code,
    );
    /// Every callback asks for this position; faults are kept and skipped.
    struct App(u32, Vec<FaultKind>);
    impl Host for App {
        type Error = Infallible;
        fn call(
            &mut self,
            _: &mut HostContext<'_, '_>,
            _: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            Ok(HostReturn::Jump(self.0))
        }
        fn access_trap(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: Reference,
        ) -> VmResult<Trap, Self::Error> {
            cx.push(Value::Int(6))?;
            Ok(Trap::Jump(self.0))
        }
        fn exception(
            &mut self,
            _: &mut HostContext<'_, '_>,
            e: &VmError<Self::Error>,
        ) -> VmResult<Recovery, Self::Error> {
            self.1.push(e.fault.kind);
            Ok(Recovery::Continue)
        }
    }
    let run = |vm: &mut Vm<'_>, f: u32, at: u32| {
        let mut app = App(at, Vec::new());
        let v = vm.call(&mut app, id(&script, f), Vec::new()).unwrap();
        (v.unwrap().as_int().unwrap(), app.1)
    };
    // The host has no script position to continue at.
    let refused = |vm: &mut Vm<'_>, symbol: SymbolId| {
        let e = vm
            .invoke_from_stack(&mut App(11, Vec::new()), symbol)
            .unwrap_err();
        assert_eq!(e.fault.kind, FaultKind::InvalidReturn);
        assert_eq!((vm.stack_len(), vm.call_depth()), (0, 0));
    };
    let mut vm = vm_of(&script);
    let (f, h, k) = (0, 2, 3);
    let (skip, ext) = (id(&script, 1), id(&script, 5));
    vm.set_access_trap(id(&script, 4), true).unwrap();
    // A trap keeps what it pushed. No instruction starts at 12: the asking
    // instruction fails and the next one follows.
    assert_eq!(run(&mut vm, h, 29), (6, vec![]));
    assert_eq!(run(&mut vm, h, 12), (3, vec![FaultKind::CodeBoundary]));
    for may_decline in [false, true] {
        if may_decline {
            vm.override_raw_or_bytecode(skip, 0).unwrap();
        } else {
            vm.override_raw(skip, 0).unwrap();
        }
        assert_eq!(run(&mut vm, f, 11), (2, vec![]));
        assert_eq!(run(&mut vm, f, 12), (1, vec![FaultKind::CodeBoundary]));
        refused(&mut vm, skip);
    }
    for observed in [false, true] {
        if observed {
            vm.default_external_zero(Some(0));
        } else {
            vm.default_external_raw(0);
        }
        assert_eq!(run(&mut vm, k, 36), (5, vec![]));
        // The failed call still leaves its declared result.
        assert_eq!(run(&mut vm, k, 12), (0, vec![FaultKind::CodeBoundary]));
        refused(&mut vm, ext);
    }
    // A typed callback returns to its caller and cannot choose either.
    vm.override_function(skip, 0, &[], DataType::Void).unwrap();
    assert_eq!(run(&mut vm, f, 11), (1, vec![FaultKind::InvalidReturn]));
    refused(&mut vm, skip);
}

#[test]
fn own_variables_are_restored_after_a_call_and_returned_as_its_values() {
    fn copy(v: &Value) -> Value {
        match v {
            Value::Int(n) => Value::Int(*n),
            Value::Float(n) => Value::Float(*n),
            Value::Bytes(b) => Value::Bytes(b.clone()),
            Value::Instance(i) => Value::Instance(*i),
            Value::Function(n) => Value::Function(*n),
        }
    }
    // R(var T P): P = arg; EXT(); return P, L or L[1]. EXT fills the local and, in the
    // outer call, calls R again.
    struct App<'a> {
        r: SymbolId,
        result: Reference,
        values: [&'a Value; 2],
        depth: usize,
        inner: Option<Value>,
    }
    impl Host for App<'_> {
        type Error = Infallible;
        fn call(
            &mut self,
            cx: &mut HostContext<'_, '_>,
            _: HostCall,
        ) -> VmResult<HostReturn, Self::Error> {
            let value = copy(self.values[self.depth]);
            let (symbol, index) = (self.result.symbol(), self.result.index());
            cx.vm().set_global(symbol, index, value)?;
            if self.depth == 0 {
                self.depth = 1;
                let argument = Argument::Value(copy(self.values[1]));
                self.inner = cx.call(self, self.r, vec![argument])?;
                self.depth = 0;
            }
            Ok(HostReturn::Void)
        }
    }
    let text = |s: &[u8]| Value::Bytes(s.to_vec());
    // Type code, the assignment, one element's initial data and the two calls' values.
    let word = 0u32.to_le_bytes();
    let cases = [
        (2, 9, &word[..], [Value::Int(1), Value::Int(5)]),
        (1, 73, &word[..], [Value::Float(1.5), Value::Float(2.5)]),
        (3, 70, &b"\n"[..], [text(b"outer"), text(b"the inner")]),
        (5, 72, &word[..], [Value::Function(0), Value::Function(3)]),
        (
            7,
            74,
            &word[..],
            [Value::Instance(None), Value::Instance(None)],
        ),
    ];
    for (ty, store, data, mut values) in cases {
        for (returned, element) in [(1u32, 0u8), (2, 0), (2, 1)] {
            let instance = ty == 7;
            if element == 1 && (instance || ty == 5) {
                continue;
            }
            let push = if instance { 67 } else { 65 };
            let mut code = Vec::new();
            op(&mut code, push, 1);
            code.push(store);
            op(&mut code, 62, 3);
            if element == 0 {
                op(&mut code, push, returned);
            } else {
                op(&mut code, 245, returned);
                code.push(element);
            }
            code.push(60);
            let count = 1 + u32::from(element);
            let script = program(
                vec![
                    sym(b"R", 5, 1, 3, ty, &word, -1),
                    sym(b"R.P", ty, 1, 0, 0, data, -1),
                    sym(b"R.L", ty, count, 0, 0, &data.repeat(count as usize), -1),
                    sym(b"EXT", 5, 0, 9, 0, &u32::MAX.to_le_bytes(), -1),
                ],
                code,
            );
            let r = id(&script, 0);
            // Room for one saved call: two parameter or local cells and their arrays.
            let limits = Limits {
                snapshot_cells: 3 + count as usize,
                ..Limits::default()
            };
            let mut vm =
                Vm::from_script(&script, DecodeLimits::default(), Policy::default(), limits)
                    .unwrap();
            vm.register_external(id(&script, 3), 0, &[], DataType::Void)
                .unwrap();
            vm.set_recursive_locals(r, true).unwrap();
            if instance {
                values = [1, 2].map(|k| Value::Instance(vm.allocate_transient(HostKey(k)).ok()));
            }
            let result = vm
                .reference(id(&script, returned), usize::from(element), None)
                .unwrap();
            let mut app = App {
                r,
                result,
                values: [&values[0], &values[1]],
                depth: 0,
                inner: None,
            };
            let mut settled = None;
            for _ in 0..3 {
                let argument = Argument::Value(copy(&values[0]));
                let outer = vm.call(&mut app, r, vec![argument]).unwrap();
                // Compared without printing: a failure names the case.
                assert!(
                    outer.as_ref() == Some(&values[0]) && app.inner.as_ref() == Some(&values[1]),
                    "type {ty}, symbol {returned}[{element}]"
                );
                // Nothing stays charged: every call ends with the same storage.
                let used = (vm.state().cell_count(), vm.state().string_bytes());
                assert_eq!(*settled.get_or_insert(used), used);
            }
            // Two results on the stack at once are the two calls' own.
            app.depth = 1;
            for value in &values {
                app.values = [value, value];
                vm.push(copy(value)).unwrap();
                vm.call_from_stack(&mut app, r).unwrap();
            }
            assert!(
                vm.stack()
                    .zip(&values)
                    .all(|(e, v)| matches!(e, StackEntry::Value(e) if e == v))
            );
            // So a result is no assignment target; only a string is a temporary one.
            assert_eq!(vm.pop_reference().is_ok(), ty == 3);
        }
    }
}

#[test]
fn interned_transients_keep_one_identity_per_host_key() {
    let script = program(
        vec![sym(b"F", 5, 0, 1, 0, &0u32.to_le_bytes(), -1)],
        vec![60],
    );
    let mut vm = vm_of(&script);
    let a = vm.intern_transient(HostKey(0x1000)).unwrap();
    let b = vm.intern_transient(HostKey(0x2000)).unwrap();
    assert_ne!(a, b);
    assert_eq!(vm.intern_transient(HostKey(0x1000)).unwrap(), a);
    assert_eq!(vm.state().instance_count(), 2);
    assert_eq!(
        vm.state().instance_backend(a).unwrap(),
        InstanceBackend::Transient(HostKey(0x1000))
    );
    // Plain allocation stays separate and is never handed out by interning.
    let c = vm.allocate_transient(HostKey(0x3000)).unwrap();
    assert_ne!(vm.intern_transient(HostKey(0x3000)).unwrap(), c);
    assert_eq!(vm.state().instance_count(), 4);
}

#[test]
fn code_index_scans_forward_from_an_instruction_boundary() {
    let script = dispatch_script();
    let vm = vm_of(&script);
    let g = script.get(id(&script, 1)).unwrap().address().unwrap() as u32;
    let body: Vec<_> = vm
        .code()
        .decoded()
        .instructions_from(g)
        .unwrap()
        .take_while(|i| i.op != daedalus::Opcode::Rsr)
        .map(|i| i.op)
        .collect();
    use daedalus::Opcode::*;
    assert_eq!(body, [Pushv, Movi, Pushv, Pushi, Add]);
    assert_eq!(vm.code().decoded().instructions_from(g).unwrap().len(), 8);
    assert!(vm.code().decoded().instructions_from(g + 1).is_err());
}
