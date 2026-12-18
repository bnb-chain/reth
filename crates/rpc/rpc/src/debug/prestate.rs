//! Observe account accesses before rollback. Gas checks alone can load accounts into the
//! journal, so journal membership cannot determine which empty accounts Go would report.
use super::*;
use crate::native_reads::{self, NativeReads};
use alloy_consensus::{transaction::Recovered, Transaction};
use alloy_rpc_types_trace::geth::{AccountState, GethTrace, PreStateConfig, PreStateFrame};
use evm2::{
    env::BlockEnv,
    interpreter::{op, Host, InstrStop, Interpreter, Message, MessageKind, MessageResult},
    EvmTypesHost, Inspector, InspectorConfig, TxResultWithState,
};

#[derive(Default)]
pub(super) struct Observations {
    config: Option<PreStateConfig>,
    reads: NativeReads,
    pending: Option<(Address, Option<U256>)>,
}

type Inspectors = (DebugInspector, Observations);

pub(super) fn inspect<R, E>(
    inspector: DebugInspector,
    execute: impl FnOnce(Inspectors) -> Result<(Inspectors, R), E>,
) -> Result<(DebugInspector, Observations, R), E> {
    let config = match &inspector {
        DebugInspector::PreStateTracer(_, config) => Some(*config),
        DebugInspector::Mux(_, config) => config
            .0
            .get(&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::PreStateTracer))
            .and_then(|opts| opts.clone().unwrap_or_default().into_pre_state_config().ok()),
        _ => None,
    };
    let (result, native) = native_reads::capture(config.is_some(), || {
        execute((inspector, Observations { config, ..Default::default() }))
    });
    let ((inspector, mut observations), output) = result?;
    observations.reads.fee_recipient = native.fee_recipient;
    observations.reads.precompiles = native.precompiles;
    for (address, keys) in native.accounts {
        observations.reads.accounts.entry(address).or_default().extend(keys);
    }
    Ok((inspector, observations, output))
}

impl Observations {
    pub(super) fn get_trace<T: EvmTypesHost<Tx: Transaction>>(
        mut self,
        inspector: &mut DebugInspector,
        context: Option<TransactionContext>,
        tx: &Recovered<T::Tx>,
        block: &BlockEnv<T>,
        result: &TxResultWithState<T>,
        db: &mut dyn DynDatabase,
    ) -> Result<DebugTrace, DebugInspectorError> {
        let mut trace = inspector.get_trace(context, tx, block, result, db)?;
        let Some(config) = self.config else { return Ok(trace) };
        let DebugTrace::Geth(frame) = &mut trace else { return Ok(trace) };
        let frame = if let GethTrace::MuxTracer(mux) = frame {
            let kind =
                GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::PreStateTracer);
            let Some(frame) = mux.0.get_mut(&kind) else { return Ok(trace) };
            frame
        } else {
            frame
        };
        self.reads.accounts.entry(tx.signer()).or_default();
        self.reads.accounts.entry(block.beneficiary).or_default();
        if let Some(to) = tx.to() {
            self.reads.accounts.entry(to).or_default();
        }
        for auth in tx.authorization_list().unwrap_or_default() {
            if let Ok(authority) = auth.recover_authority() {
                self.reads.accounts.entry(authority).or_default();
            }
        }
        let GethTrace::PreStateTracer(frame) = frame else { return Ok(trace) };
        let pre = match frame {
            PreStateFrame::Default(pre) => pre,
            PreStateFrame::Diff(diff) => {
                // Geth diffs the accounts observed by the tracer, not every protocol write.
                if let Some(address) = self.reads.fee_recipient &&
                    !self.reads.accounts.contains_key(&address)
                {
                    diff.pre.remove(&address);
                    diff.post.remove(&address);
                }
                // Geth compares an omitted pre-code hash as KECCAK_EMPTY, but reads a
                // zero post-code hash for an absent native contract. Preserve real changes.
                for address in self.reads.precompiles {
                    if !diff.post.contains_key(&address) &&
                        !diff.pre.contains_key(&address) &&
                        db.get_account(&address)
                            .map_err(DebugInspectorError::Database)?
                            .is_none()
                    {
                        diff.post.insert(
                            address,
                            AccountState { code_hash: Some(B256::ZERO), ..Default::default() },
                        );
                    }
                }
                return Ok(trace)
            }
        };
        // Use the original state for reverted reads and rejected creation candidates.
        // The final journal may omit these entirely, even for a prefunded address.
        pre.0.retain(|address, _| self.reads.accounts.contains_key(address));
        for (address, keys) in self.reads.accounts {
            let account = match pre.0.entry(address) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let original = db
                        .get_account(&address)
                        .map_err(DebugInspectorError::Database)?
                        .unwrap_or_default();
                    if !config.include_empty() && original.is_empty() {
                        continue
                    }
                    let code = if config.code_enabled() && !original.is_empty_code_hash() {
                        let bytecode = match original.code {
                            Some(code) => code,
                            None => db
                                .get_code_by_hash(&original.code_hash)
                                .map_err(DebugInspectorError::Database)?,
                        };
                        Some(bytecode.original_bytes())
                    } else {
                        None
                    };
                    entry.insert(AccountState::from_account_info(
                        original.nonce,
                        original.balance,
                        code,
                    ))
                }
            };
            if config.storage_enabled() {
                account.storage.retain(|slot, _| keys.contains(&U256::from_be_bytes(slot.0)));
                for key in keys {
                    if let std::collections::btree_map::Entry::Vacant(slot) =
                        account.storage.entry(B256::from(key))
                    {
                        let value = db
                            .get_storage(&address, &key)
                            .map_err(DebugInspectorError::Database)?;
                        slot.insert(B256::from(value));
                    }
                }
            }
        }
        Ok(trace)
    }
}

impl<T: EvmTypesHost> Inspector<T> for Observations {
    fn inspector_config(&self) -> InspectorConfig {
        if self.config.is_some() {
            InspectorConfig::new()
        } else {
            InspectorConfig::without_steps()
        }
    }

    fn call(
        &mut self,
        _: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if self.config.is_some() {
            self.reads.accounts.entry(message.call_target).or_default();
            self.reads.accounts.entry(message.code_address).or_default();
        }
        None
    }

    fn create(
        &mut self,
        _: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if self.config.is_some() && message.kind != MessageKind::Create2 {
            self.reads.accounts.entry(message.destination).or_default();
        }
        None
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if self.config.is_none() {
            return
        }
        let op = interp.opcode();
        let stack = interp.stack();
        let caller = interp.message().destination;
        self.pending = match op {
            op::BALANCE |
            op::EXTCODEHASH |
            op::EXTCODESIZE |
            op::EXTCODECOPY |
            op::SELFDESTRUCT => {
                stack.peek(0).map(|addr| (Address::from_word(B256::from(addr)), None))
            }
            op::SLOAD | op::SSTORE if self.config.is_some_and(|c| !c.is_diff_mode()) => {
                stack.peek(0).map(|key| (caller, Some(key)))
            }
            _ => None,
        };
        // Diff mode needs explicit account accesses to distinguish a fee payment
        // from a user transfer. Creation candidates and storage are in the journal.
        if self.config.is_some_and(|config| config.is_diff_mode()) {
            return
        }
        // Observe CREATE before static-context and balance failures, after gas checks.
        // CREATE2 needs the raw offset, which the message hook discards for empty initcode.
        if op == op::CREATE && interp.is_static() ||
            op == op::CREATE2 && interp.spec().enables(evm2::SpecId::PETERSBURG)
        {
            let (Some(offset), Some(size)) = (stack.peek(1), stack.peek(2)) else { return };
            let Ok(size) = usize::try_from(size) else { return };
            let shanghai = interp.spec().enables(evm2::SpecId::SHANGHAI);
            if shanghai && size > interp.version().max_initcode_size {
                return
            }
            let end = if size == 0 {
                0
            } else {
                let Some(end) =
                    usize::try_from(offset).ok().and_then(|start| start.checked_add(size))
                else {
                    return
                };
                end
            };
            let memory = interp.memory();
            let gas = &interp.version().gas_params;
            let cost = if op == op::CREATE2 {
                gas.create2_cost(size)
            } else {
                gas.get(evm2::version::GasId::Create)
            }
            .saturating_add(
                gas.memory_cost(end.div_ceil(32))
                    .saturating_sub(gas.memory_cost(memory.len().div_ceil(32))),
            )
            .saturating_add(if shanghai { gas.initcode_cost(size) } else { 0 });
            if cost > interp.gas().remaining() {
                return
            }
            if op == op::CREATE {
                // The executing account is already warm.
                if let Ok(info) = interp.host().load_account(&caller, false, false) {
                    self.reads.accounts.entry(caller.create(info.nonce)).or_default();
                }
                return
            }
            let Some(salt) = stack.peek(3) else { return };
            let Ok(offset) = usize::try_from(offset.wrapping_to::<u64>()) else { return };
            let Some(end) = offset.checked_add(size) else { return };
            if end.saturating_sub(memory.len()) > 1024 * 1024 {
                return
            }
            let mut init = vec![0; size];
            let overlap = size.min(memory.len().saturating_sub(offset));
            if overlap > 0 {
                init[..overlap].copy_from_slice(memory.slice(offset, overlap));
            }
            self.reads
                .accounts
                .entry(caller.create2_from_code(B256::from(salt), init))
                .or_default();
        }
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if let Some((address, key)) = self.pending.take() &&
            !interp.result().is_err_and(InstrStop::is_halt)
        {
            let slots = self.reads.accounts.entry(address).or_default();
            if let Some(key) = key {
                slots.insert(key);
            }
        }
    }
}

#[cfg(test)]
mod rpc_tests;
