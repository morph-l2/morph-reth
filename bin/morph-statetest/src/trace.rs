//! EIP-3155 execution tracer for debugging fixtures.
//!
//! Streams one JSON struct log per executed opcode, in the line format of `geth --json`.

use alloy_primitives::U256;
use evm2::{
    EvmTypesHost, Inspector,
    interpreter::{InstrStop, Interpreter, Message, MessageResult, opcode::OpCode},
};
use serde::Serialize;
use std::io::Write;

/// Per-opcode state captured in `step`, emitted once its gas cost and stop outcome are known.
#[derive(Debug)]
struct PendingStep {
    pc: usize,
    op: u8,
    gas: u64,
    stack: Vec<U256>,
    depth: u16,
    mem_size: usize,
    refund: i64,
}

/// One serialized EIP-3155 struct-log line.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TraceStep<'a> {
    pc: usize,
    op: u8,
    gas: String,
    gas_cost: String,
    stack: &'a [U256],
    depth: u64,
    return_data: &'static str,
    refund: String,
    mem_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    op_name: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// EIP-3155 struct-log tracer writing to `out`.
#[derive(Debug)]
pub(crate) struct Eip3155Tracer<W> {
    out: W,
    pending: Option<PendingStep>,
}

impl<W: Write> Eip3155Tracer<W> {
    pub(crate) const fn new(out: W) -> Self {
        Self { out, pending: None }
    }

    /// Emits the pending step with the gas spent since it was captured and any fault/revert marker.
    ///
    /// CALL- and CREATE-family opcodes that enter a child frame never reach `step_end` before the
    /// child executes: dispatch unwinds into the frame machinery instead, so their step is flushed
    /// from the `call`/`create` hooks with `error = None`.
    fn flush_pending<T: EvmTypesHost>(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        error: Option<String>,
    ) {
        let Some(step) = self.pending.take() else {
            return;
        };
        let gas_cost = if error.is_some() && interp.result().is_err_and(InstrStop::is_out_of_gas) {
            step.gas
        } else {
            step.gas.saturating_sub(interp.gas().remaining())
        };
        let line = TraceStep {
            pc: step.pc,
            op: step.op,
            gas: format!("{:#x}", step.gas),
            gas_cost: format!("{gas_cost:#x}"),
            stack: &step.stack,
            depth: u64::from(step.depth) + 1,
            return_data: "0x",
            refund: format!("{:#x}", step.refund.max(0)),
            mem_size: step.mem_size,
            op_name: OpCode::new(step.op).map(OpCode::as_str),
            error,
        };
        if let Ok(encoded) = serde_json::to_string(&line) {
            // Diagnostic output only: a broken pipe must not abort execution.
            let _ = writeln!(self.out, "{encoded}");
        }
    }
}

impl<W: Write, T: EvmTypesHost> Inspector<T> for Eip3155Tracer<W> {
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.pending = Some(PendingStep {
            pc: interp.pc(),
            op: interp.opcode(),
            gas: interp.gas().remaining(),
            stack: interp.stack().as_slice().to_vec(),
            depth: interp.message().depth,
            mem_size: interp.memory().len(),
            refund: interp.gas().refunded(),
        });
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let error = interp
            .result()
            .err()
            .filter(|stop| !stop.is_success() && !matches!(stop, InstrStop::Reload))
            .map(|stop| format!("{stop:?}"));
        self.flush_pending(interp, error);
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        _message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.flush_pending(interp, None);
        None
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        _message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.flush_pending(interp, None);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::transaction::Recovered;
    use alloy_primitives::{Address, Bytes, TxKind, address};
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
        interpreter::opcode::op,
    };
    use morph_chainspec::hardfork::MorphHardfork;
    use morph_revm::{FeeFrameFilter, MorphBlockEnv, MorphTxEnv, morph_evm, morph_evm_env};
    use serde_json::Value;

    const CALLER: Address = address!("1000000000000000000000000000000000000001");
    const CALLEE: Address = address!("1000000000000000000000000000000000000002");
    const CHILD: Address = address!("1000000000000000000000000000000000000003");

    fn run_trace(fork: MorphHardfork, gas_limit: u64, code: &[u8]) -> Vec<Value> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &CALLER,
            AccountInfo::default().with_balance(U256::from(1u128 << 60)),
        );
        db.insert_account_info(
            &CALLEE,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code))),
        );
        run_trace_with_db(fork, gas_limit, db)
    }

    fn run_trace_with_db(fork: MorphHardfork, gas_limit: u64, db: InMemoryDB) -> Vec<Value> {
        let block = MorphBlockEnv {
            number: U256::from(1u64),
            gas_limit: U256::from(30_000_000u64),
            timestamp: U256::from(1_000u64),
            ..Default::default()
        };
        let mut evm = morph_evm(db, morph_evm_env(fork, 1, 30_000_000, block));
        let tx = Recovered::new_unchecked(
            MorphTxEnv {
                tx_type: 0x02,
                chain_id: Some(1),
                kind: TxKind::Call(CALLEE),
                gas_limit,
                gas_price: 1,
                gas_priority_fee: Some(1),
                ..Default::default()
            },
            CALLER,
        );

        let mut buf = Vec::new();
        {
            let mut tracer = FeeFrameFilter::new(Eip3155Tracer::new(&mut buf));
            let _ = evm.transact_with_inspector(&tx, &mut tracer);
        }
        String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    #[test]
    fn normal_stop_and_return_steps_omit_error() {
        let stop_steps = run_trace(MorphHardfork::Jade, 100_000, &[op::PUSH1, 0x01, op::STOP]);
        assert_eq!(stop_steps.len(), 2);
        assert_eq!(stop_steps[0]["opName"], "PUSH1");
        assert!(stop_steps[0].get("error").is_none());
        assert_eq!(stop_steps[1]["opName"], "STOP");
        assert!(stop_steps[1].get("error").is_none());

        let return_steps = run_trace(
            MorphHardfork::Jade,
            100_000,
            &[op::PUSH1, 0x00, op::PUSH1, 0x00, op::RETURN],
        );
        assert_eq!(return_steps.len(), 3);
        assert_eq!(return_steps[2]["opName"], "RETURN");
        assert!(return_steps[2].get("error").is_none());
    }

    #[test]
    fn invalid_disabled_and_undefined_opcodes_emit_eip3155_errors_and_omit_unknown_opname() {
        // 0xFE (`INVALID`) keeps `opName: "INVALID"` and tags `error: "InvalidFEOpcode"`.
        let fe_steps = run_trace(MorphHardfork::Jade, 100_000, &[op::INVALID]);
        assert_eq!(fe_steps.len(), 1);
        assert_eq!(fe_steps[0]["op"], u64::from(op::INVALID));
        assert_eq!(fe_steps[0]["opName"], "INVALID");
        assert_eq!(fe_steps[0]["error"], "InvalidFEOpcode");

        // Morph-disabled (`SELFDESTRUCT`, `BLOBHASH`, `BLOBBASEFEE`) and fork-unactivated
        // (`SLOTNUM`, `DUPN` on Jade) opcodes emit `error: "NotActivated"`.
        for disabled in [
            op::SELFDESTRUCT,
            op::BLOBHASH,
            op::BLOBBASEFEE,
            op::SLOTNUM,
            op::DUPN,
        ] {
            let steps = run_trace(MorphHardfork::Jade, 100_000, &[disabled]);
            assert_eq!(steps.len(), 1, "opcode {disabled:#x}");
            assert_eq!(steps[0]["op"], u64::from(disabled));
            assert!(
                steps[0].get("opName").is_some(),
                "known opcode {disabled:#x} keeps its table name alongside NotActivated"
            );
            assert_eq!(steps[0]["error"], "NotActivated", "opcode {disabled:#x}");
        }

        // Undefined opcode byte (`0x0c`) omits `opName` entirely (never `"UNKNOWN"`) and emits
        // `error: "OpcodeNotFound"`.
        let undef_steps = run_trace(MorphHardfork::Celadon, 100_000, &[0x0c]);
        assert_eq!(undef_steps.len(), 1);
        assert_eq!(undef_steps[0]["op"], 0x0c);
        assert!(
            undef_steps[0].get("opName").is_none(),
            "undefined opcode must omit opName, got {:?}",
            undef_steps[0]
        );
        assert_eq!(undef_steps[0]["error"], "OpcodeNotFound");
    }

    #[test]
    fn revert_stack_underflow_and_oog_emit_error() {
        let revert_steps = run_trace(
            MorphHardfork::Jade,
            100_000,
            &[op::PUSH1, 0x00, op::PUSH1, 0x00, op::REVERT],
        );
        assert_eq!(revert_steps.last().unwrap()["opName"], "REVERT");
        assert_eq!(revert_steps.last().unwrap()["error"], "Revert");

        let underflow_steps = run_trace(MorphHardfork::Jade, 100_000, &[op::POP]);
        assert_eq!(underflow_steps.len(), 1);
        assert_eq!(underflow_steps[0]["opName"], "POP");
        assert_eq!(underflow_steps[0]["error"], "StackUnderflow");

        // Intrinsic gas is 21,000; 21,002 leaves 2 gas for `PUSH1` (cost 3) -> `OutOfGas`.
        let oog_steps = run_trace(MorphHardfork::Jade, 21_002, &[op::PUSH1, 0x01]);
        assert_eq!(oog_steps.len(), 1);
        assert_eq!(oog_steps[0]["opName"], "PUSH1");
        assert_eq!(oog_steps[0]["gas"], "0x2");
        assert_eq!(oog_steps[0]["gasCost"], "0x2");
        assert_eq!(oog_steps[0]["error"], "OutOfGas");
    }

    #[test]
    fn nested_call_flushes_parent_without_error_before_faulting_child_step() {
        // Parent: STATICCALL(gas=50_000, addr=CHILD, argsOffset=0, argsSize=0, retOffset=0, retSize=0), STOP
        let mut parent = vec![
            op::PUSH1,
            0x00, // retSize
            op::PUSH1,
            0x00, // retOffset
            op::PUSH1,
            0x00, // argsSize
            op::PUSH1,
            0x00, // argsOffset
            op::PUSH20,
        ];
        parent.extend_from_slice(CHILD.as_slice());
        parent.extend_from_slice(&[
            op::PUSH2,
            0xc3,
            0x50, // 50,000 gas
            op::STATICCALL,
            op::STOP,
        ]);

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &CALLER,
            AccountInfo::default().with_balance(U256::from(1u128 << 60)),
        );
        db.insert_account_info(
            &CALLEE,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from(parent))),
        );
        db.insert_account_info(
            &CHILD,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0x0c]))),
        );

        let steps = run_trace_with_db(MorphHardfork::Jade, 200_000, db);
        let staticcall_idx = steps
            .iter()
            .position(|s| s.get("opName").and_then(Value::as_str) == Some("STATICCALL"))
            .expect("STATICCALL step present");

        assert_eq!(steps[staticcall_idx]["depth"], 1);
        assert!(steps[staticcall_idx].get("error").is_none());

        // Immediately following step is child's faulting undefined opcode at depth 2.
        let child_step = &steps[staticcall_idx + 1];
        assert_eq!(child_step["depth"], 2);
        assert_eq!(child_step["op"], 0x0c);
        assert!(child_step.get("opName").is_none());
        assert_eq!(child_step["error"], "OpcodeNotFound");

        // Parent resumes at STOP (depth 1, no error).
        let final_step = &steps[staticcall_idx + 2];
        assert_eq!(final_step["depth"], 1);
        assert_eq!(final_step["opName"], "STOP");
        assert!(final_step.get("error").is_none());
    }
}
