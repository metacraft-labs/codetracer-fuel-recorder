//! FuelVM interpreter wrapper with single-stepping support.
//!
//! Wraps fuel-vm's `Interpreter` to provide single-step execution with
//! trace event collection via a callback.

use eyre::{Result, eyre};
use fuel_asm::{Instruction, RawInstruction, RegId};
use fuel_tx::{
    ConsensusParameters, Contract, Input, Output, Receipt, StorageSlot, TransactionBuilder,
    TxPointer, UtxoId,
};
use fuel_types::{Bytes32, ContractId, Salt};
use fuel_vm::interpreter::{Interpreter, Memory, NotSupportedEcal};
use fuel_vm::prelude::*;

/// State captured at each single-step of FuelVM execution.
pub struct StepState {
    /// Program counter value (relative to script start).
    pub pc: u64,
    /// Copy of all 64 registers.
    pub registers: Vec<u64>,
    /// Receipts accumulated so far.
    pub receipts: Vec<Receipt>,
    /// The current instruction at this step (if readable).
    pub instruction: Option<Instruction>,
    /// The contract whose code is executing: zero for the script itself.
    /// `pc` is relative to the start of that contract's code.
    pub contract: ContractId,
}

/// Variable outputs a script calling contracts gets, one per coin
/// transfer to an address it may make.
const VARIABLE_OUTPUTS: usize = 4;

/// A contract deployed before the script runs, so the script can call it.
#[derive(Debug, Clone)]
pub struct ContractCode {
    /// The contract bytecode (`<name>.bin`).
    pub bytecode: Vec<u8>,
    /// The initial storage (`<name>-storage_slots.json`).
    pub storage_slots: Vec<StorageSlot>,
    /// The deployment salt: the `salt` of the script's
    /// `[contract-dependencies]` entry, zero when it names none.
    pub salt: Salt,
}

impl ContractCode {
    /// The id the contract is deployed under: forc derives a contract
    /// dependency's `CONTRACT_ID` the same way, from the code, the initial
    /// storage and the dependency's salt.
    pub fn id(&self) -> ContractId {
        let contract = Contract::from(self.bytecode.clone());
        let root = contract.root();
        let state_root = Contract::initial_state_root(self.storage_slots.iter());
        contract.id(&self.salt, &root, &state_root)
    }
}

/// Wrapper around the FuelVM interpreter that supports single-stepping
/// execution and collecting trace events via a callback.
pub struct FuelInterpreter {
    /// The raw bytecode to execute as a script.
    bytecode: Vec<u8>,
    /// Contracts deployed before the script runs.
    contracts: Vec<ContractCode>,
}

/// Read the next instruction from the interpreter's memory at the current PC.
fn get_next_instruction<M, S, Tx>(
    vm: &Interpreter<M, S, Tx, NotSupportedEcal>,
) -> Option<Instruction>
where
    M: Memory,
{
    let pc = vm.registers()[RegId::PC];
    let raw = RawInstruction::from_be_bytes(vm.memory().read_bytes(pc).ok()?);
    Instruction::try_from(raw).ok()
}

impl FuelInterpreter {
    /// Create a new interpreter wrapper for the given program bytecode.
    pub fn new(bytecode: Vec<u8>) -> Result<Self> {
        if bytecode.is_empty() {
            return Err(eyre!("bytecode is empty"));
        }
        Ok(Self {
            bytecode,
            contracts: Vec::new(),
        })
    }

    /// Deploy `contracts` (each with its own salt) before running the
    /// script, and make each an input of the script transaction so the
    /// script can call it. Contracts with the same id (the same code,
    /// storage and salt) are one contract, deployed once.
    pub fn with_contracts(mut self, contracts: Vec<ContractCode>) -> Self {
        let mut seen = Vec::new();
        self.contracts = contracts
            .into_iter()
            .filter(|c| {
                let id = c.id();
                let new = !seen.contains(&id);
                seen.push(id);
                new
            })
            .collect();
        self
    }

    /// Execute the program with single-stepping, calling `callback` at each step.
    ///
    /// The callback receives a `StepState` with the current execution state.
    /// Returns the total number of steps executed.
    pub fn run_with_callback<F>(&self, callback: F) -> Result<usize>
    where
        F: FnMut(&StepState),
    {
        let RunOutcome { step_count, .. } = self.run(callback)?;
        Ok(step_count)
    }

    /// Execute the program with single-stepping, calling `callback` at each
    /// step, and additionally return the **final** list of receipts the
    /// FuelVM accumulated by the time it reached a terminal
    /// `ProgramState::Return` / `ReturnData` / `Revert`.
    ///
    /// Terminal receipts (`Receipt::Revert`, `Receipt::Return`,
    /// `Receipt::ReturnData`, the always-final `Receipt::ScriptResult`) are
    /// appended by the VM **after** the last single-step breakpoint fires —
    /// no in-loop `callback` invocation observes them.  Callers that need
    /// to surface terminal failures (e.g. a `RVRT` revert routed through
    /// `EventLogKind::Error`) MUST drain the trailing receipts returned
    /// here.  Mirrors the cross-recorder convention: terminal failures
    /// (panic / abort / throw / fail / revert) MUST surface as a
    /// `RecordEvent::Error` io_event.
    ///
    /// See `tests/test_tracer.rs::test_error_paths_test_emits_revert_event`
    /// for the regression that drove this hook.
    pub fn run<F>(&self, mut callback: F) -> Result<RunOutcome>
    where
        F: FnMut(&StepState),
    {
        self.run_with_memory(|step, _memory| callback(step))
    }

    /// Like [`Self::run`], also giving the callback read access to the VM's
    /// memory at the step: `memory(addr, len)` is the `len` bytes at `addr`,
    /// or `None` when that range is not readable.
    pub fn run_with_memory<F>(&self, mut callback: F) -> Result<RunOutcome>
    where
        F: FnMut(&StepState, &dyn Fn(u64, usize) -> Option<Vec<u8>>),
    {
        let mut vm = Interpreter::<_, _, _, NotSupportedEcal>::with_memory_storage();
        vm.set_single_stepping(true);

        let consensus_params = ConsensusParameters::standard();
        for contract in &self.contracts {
            let mut slots = contract.storage_slots.clone();
            slots.sort();
            let create =
                TransactionBuilder::create(contract.bytecode.clone().into(), contract.salt, slots)
                    .add_fee_input()
                    .add_contract_created()
                    .finalize()
                    .into_checked(Default::default(), &consensus_params)
                    .map_err(|e| eyre!("failed to check contract deployment: {e:?}"))?
                    .into_ready(
                        0,
                        consensus_params.gas_costs(),
                        consensus_params.fee_params(),
                        None,
                    )
                    .map_err(|e| eyre!("failed to finalize contract deployment: {e:?}"))?;
            vm.deploy(create)
                .map_err(|e| eyre!("contract deployment failed: {e:?}"))?;
        }

        let mut builder = TransactionBuilder::script(self.bytecode.clone(), vec![]);
        builder
            .script_gas_limit(1_000_000)
            .maturity(Default::default())
            .add_fee_input();
        for (i, contract) in self.contracts.iter().enumerate() {
            builder.add_input(Input::contract(
                UtxoId::new(Bytes32::zeroed(), i as u16),
                Bytes32::zeroed(),
                Bytes32::zeroed(),
                TxPointer::default(),
                contract.id(),
            ));
        }
        for i in 0..self.contracts.len() {
            // Input 0 is the fee coin; the contracts follow it.
            builder.add_output(Output::contract(
                i as u16 + 1,
                Bytes32::zeroed(),
                Bytes32::zeroed(),
            ));
        }
        if !self.contracts.is_empty() {
            // Room for coins a contract sends to an address (`TransferOut`):
            // the VM fills a variable output per transfer.
            for _ in 0..VARIABLE_OUTPUTS {
                builder.add_output(Output::variable(Default::default(), 0, Default::default()));
            }
        }
        let tx = builder
            .finalize()
            .into_checked(Default::default(), &consensus_params)
            .map_err(|e| eyre!("failed to check tx: {e:?}"))?
            .into_ready(
                0,
                consensus_params.gas_costs(),
                consensus_params.fee_params(),
                None,
            )
            .map_err(|e| eyre!("failed to finalize tx: {e:?}"))?;

        let mut state = *vm
            .transact(tx)
            .map_err(|e| eyre!("transact failed: {e:?}"))?
            .state();

        let mut step_count = 0;

        loop {
            match state {
                ProgramState::Return(_) | ProgramState::ReturnData(_) | ProgramState::Revert(_) => {
                    break;
                }
                ProgramState::RunProgram(debug_eval) => {
                    if let DebugEval::Breakpoint(bp) = debug_eval {
                        let instruction = get_next_instruction(&vm);
                        let registers = vm.registers().to_vec();
                        let receipts = vm.receipts().to_vec();

                        let step = StepState {
                            pc: bp.pc(),
                            registers,
                            receipts,
                            instruction,
                            contract: *bp.contract(),
                        };

                        let memory = |addr: u64, len: usize| -> Option<Vec<u8>> {
                            vm.memory().read(addr, len).ok().map(|b| b.to_vec())
                        };
                        callback(&step, &memory);
                        step_count += 1;
                    }
                    state = vm.resume().map_err(|e| eyre!("resume failed: {e:?}"))?;
                }
                ProgramState::VerifyPredicate(_) => {
                    state = vm.resume().map_err(|e| eyre!("resume failed: {e:?}"))?;
                }
            }
        }

        Ok(RunOutcome {
            step_count,
            final_receipts: vm.receipts().to_vec(),
        })
    }
}

impl FuelInterpreter {
    /// Verify the bytecode as a predicate (with empty predicate data),
    /// calling `callback` before each instruction: the predicate guards a
    /// coin input of an otherwise empty script transaction.
    ///
    /// fuel-vm's debugger cannot resume a predicate, so the predicate is
    /// stepped one instruction at a time instead. What the predicate
    /// returned is its entry function's return value.
    pub fn run_predicate_with_memory<F>(&self, mut callback: F) -> Result<RunOutcome>
    where
        F: FnMut(&StepState, &dyn Fn(u64, usize) -> Option<Vec<u8>>),
    {
        use fuel_vm::context::Context;
        use fuel_vm::interpreter::{InterpreterParams, MemoryInstance};
        use fuel_vm::predicate::RuntimePredicate;
        use fuel_vm::state::ExecuteState;
        use fuel_vm::storage::predicate::{EmptyStorage, PredicateStorage};

        let consensus_params = ConsensusParameters::standard();
        let gas_limit = consensus_params.predicate_params().max_gas_per_predicate();
        let mut tx = TransactionBuilder::script(vec![], vec![])
            .script_gas_limit(1_000_000)
            .add_input(Input::coin_predicate(
                UtxoId::new(Bytes32::zeroed(), 0),
                Input::predicate_owner(&self.bytecode),
                1,
                *consensus_params.base_asset_id(),
                TxPointer::default(),
                gas_limit,
                self.bytecode.clone(),
                vec![],
            ))
            .finalize();
        tx.precompute(&consensus_params.chain_id())
            .map_err(|e| eyre!("failed to prepare predicate tx: {e:?}"))?;
        let tx_offset = consensus_params.tx_params().tx_offset();
        let program = RuntimePredicate::from_tx(&tx, tx_offset, 0)
            .ok_or_else(|| eyre!("predicate input not found"))?;

        let mut vm: Interpreter<_, _, Script, NotSupportedEcal> = Interpreter::with_storage(
            MemoryInstance::new(),
            PredicateStorage::new(EmptyStorage),
            InterpreterParams::new(0, &consensus_params),
        );
        vm.init_predicate(Context::PredicateVerification { program }, tx, gas_limit)
            .map_err(|e| eyre!("predicate init failed: {e:?}"))?;

        let mut step_count = 0;
        let mut receipts = Vec::new();
        loop {
            let registers = vm.registers().to_vec();
            let pc = registers[RegId::PC.to_u8() as usize]
                .saturating_sub(registers[RegId::IS.to_u8() as usize]);
            let step = StepState {
                pc,
                registers,
                receipts: receipts.clone(),
                instruction: get_next_instruction(&vm),
                contract: ContractId::zeroed(),
            };
            let memory = |addr: u64, len: usize| -> Option<Vec<u8>> {
                vm.memory().read(addr, len).ok().map(|b| b.to_vec())
            };
            callback(&step, &memory);
            step_count += 1;
            match vm.execute::<true>() {
                Ok(ExecuteState::Proceed) | Ok(ExecuteState::DebugEvent(_)) => {}
                Ok(ExecuteState::Return(_))
                | Ok(ExecuteState::ReturnData(_))
                | Ok(ExecuteState::Revert(_)) => break,
                Err(e) => {
                    // A panic ends verification; report it like a script's.
                    if let Some(reason) = e.panic_reason() {
                        receipts.push(Receipt::panic(
                            ContractId::zeroed(),
                            fuel_asm::PanicInstruction::error(
                                reason,
                                step.instruction.map(|i| i.into()).unwrap_or_default(),
                            ),
                            step.registers[RegId::PC.to_u8() as usize],
                            step.registers[RegId::IS.to_u8() as usize],
                        ));
                    }
                    break;
                }
            }
        }
        Ok(RunOutcome {
            step_count,
            final_receipts: receipts,
        })
    }
}

/// Outcome of a full run via [`FuelInterpreter::run`].
pub struct RunOutcome {
    /// Number of single-step callbacks that fired.
    pub step_count: usize,
    /// All receipts the VM accumulated, including the terminal records
    /// (`Receipt::Revert` / `Receipt::Return` / `Receipt::ReturnData` /
    /// `Receipt::ScriptResult`) that are appended after the last
    /// single-step breakpoint and therefore never reach the per-step
    /// callback.
    pub final_receipts: Vec<Receipt>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuel_asm::op;

    fn contract(salt: u8) -> ContractCode {
        ContractCode {
            bytecode: vec![op::ret(0x01)].into_iter().collect(),
            storage_slots: Vec::new(),
            salt: Salt::from([salt; 32]),
        }
    }

    /// The salt is part of the id, as it is of forc's `CONTRACT_ID`, and a
    /// contract listed twice under one id is deployed once.
    #[test]
    fn contract_ids_use_the_salt_and_dedupe() {
        assert_ne!(contract(0).id(), contract(1).id());
        assert_eq!(contract(1).id(), contract(1).id());
        let interp = FuelInterpreter::new(simple_arithmetic_bytecode())
            .unwrap()
            .with_contracts(vec![contract(0), contract(1), contract(0)]);
        let ids: Vec<ContractId> = interp.contracts.iter().map(ContractCode::id).collect();
        assert_eq!(ids, vec![contract(0).id(), contract(1).id()]);
    }

    fn simple_arithmetic_bytecode() -> Vec<u8> {
        vec![
            op::movi(0x10, 10),
            op::movi(0x11, 32),
            op::add(0x12, 0x10, 0x11),
            op::muli(0x13, 0x12, 2),
            op::add(0x14, 0x13, 0x10),
            op::log(0x14, 0x00, 0x00, 0x00),
            op::ret(RegId::ONE),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn test_basic_execution() {
        let interp = FuelInterpreter::new(simple_arithmetic_bytecode()).unwrap();
        let mut steps = Vec::new();
        let count = interp
            .run_with_callback(|step| {
                steps.push(step.pc);
            })
            .unwrap();
        assert!(count > 0, "should have at least one step");
        assert_eq!(count, steps.len());
    }

    #[test]
    fn test_register_values() {
        let interp = FuelInterpreter::new(simple_arithmetic_bytecode()).unwrap();
        let mut final_registers = Vec::new();
        interp
            .run_with_callback(|step| {
                final_registers = step.registers.clone();
            })
            .unwrap();
        // After the last step (ret), the registers should have been set.
        // r16 = 10, r17 = 32, r18 = 42, r19 = 84, r20 = 94
        assert!(
            !final_registers.is_empty(),
            "final_registers should be non-empty after execution"
        );
        assert_eq!(
            final_registers[0x10], 10,
            "r16 should be 10 (movi 0x10, 10)"
        );
        assert_eq!(
            final_registers[0x11], 32,
            "r17 should be 32 (movi 0x11, 32)"
        );
        assert_eq!(
            final_registers[0x12], 42,
            "r18 should be 42 (add 0x12, 0x10, 0x11 = 10 + 32)"
        );
        assert_eq!(
            final_registers[0x13], 84,
            "r19 should be 84 (muli 0x13, 0x12, 2 = 42 * 2)"
        );
        assert_eq!(
            final_registers[0x14], 94,
            "r20 should be 94 (add 0x14, 0x13, 0x10 = 84 + 10)"
        );
    }

    #[test]
    fn test_empty_bytecode_fails() {
        let result = FuelInterpreter::new(vec![]);
        assert!(result.is_err());
    }
}
