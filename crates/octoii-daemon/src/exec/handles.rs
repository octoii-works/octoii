//! The L2 local process and terminal handle table.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::RwLock,
};

use octoii_core::ProcInstance;

use super::{HeldTerminal, StructuredProc};

#[derive(Clone, Default)]
pub(crate) struct ExecutionTable(Rc<RwLock<Rows>>);

#[derive(Default)]
struct Rows {
    drivers: BTreeMap<ProcInstance, StructuredProc>,
    terminals: BTreeMap<ProcInstance, HeldTerminal>,
    refreshing: BTreeSet<ProcInstance>,
}

pub(super) struct RefreshPermit {
    table: ExecutionTable,
    instance: ProcInstance,
}

impl Drop for RefreshPermit {
    fn drop(&mut self) {
        self.table
            .0
            .write()
            .expect("execution table write")
            .refreshing
            .remove(&self.instance);
    }
}

impl ExecutionTable {
    #[cfg(test)]
    pub(crate) fn observe_while_locked(&self, observe: impl FnOnce()) {
        let _guard = self.0.write().expect("execution table write");
        observe();
    }

    pub(crate) fn driver<T>(
        &self,
        instance: ProcInstance,
        read: impl FnOnce(Option<&StructuredProc>) -> T,
    ) -> T {
        let rows = self.0.read().expect("execution table read");
        read(rows.drivers.get(&instance))
    }

    pub(super) fn driver_ids(
        &self,
        include: impl Fn(&StructuredProc) -> bool,
    ) -> Vec<ProcInstance> {
        let rows = self.0.read().expect("execution table read");
        rows.drivers
            .iter()
            .filter_map(|(&instance, driver)| include(driver).then_some(instance))
            .collect()
    }

    pub(super) fn insert_driver(&self, instance: ProcInstance, driver: StructuredProc) {
        self.0
            .write()
            .expect("execution table write")
            .drivers
            .insert(instance, driver);
    }

    pub(super) fn take_driver(&self, instance: ProcInstance) -> Option<StructuredProc> {
        self.0
            .write()
            .expect("execution table write")
            .drivers
            .remove(&instance)
    }

    pub(super) fn refreshing(&self, instance: ProcInstance) -> bool {
        self.0
            .read()
            .expect("execution table read")
            .refreshing
            .contains(&instance)
    }

    pub(super) fn take_for_refresh(
        &self,
        instance: ProcInstance,
    ) -> Option<(StructuredProc, RefreshPermit)> {
        let mut rows = self.0.write().expect("execution table write");
        if rows.refreshing.contains(&instance) {
            return None;
        }
        let driver = rows.drivers.remove(&instance)?;
        rows.refreshing.insert(instance);
        Some((
            driver,
            RefreshPermit {
                table: self.clone(),
                instance,
            },
        ))
    }

    pub(super) fn terminal(&self, instance: ProcInstance) -> Option<HeldTerminal> {
        self.0
            .read()
            .expect("execution table read")
            .terminals
            .get(&instance)
            .cloned()
    }

    pub(super) fn insert_terminal(&self, instance: ProcInstance, terminal: HeldTerminal) {
        self.0
            .write()
            .expect("execution table write")
            .terminals
            .insert(instance, terminal);
    }

    pub(super) fn checkpoint_saved(&self, instance: ProcInstance, position: (u64, u64)) {
        if let Some(terminal) = self
            .0
            .write()
            .expect("execution table write")
            .terminals
            .get_mut(&instance)
        {
            terminal.checkpoint_position = Some(position);
        }
    }

    pub(super) fn instances(&self) -> Vec<ProcInstance> {
        let rows = self.0.read().expect("execution table read");
        rows.terminals
            .keys()
            .chain(rows.drivers.keys())
            .copied()
            .collect()
    }
}
