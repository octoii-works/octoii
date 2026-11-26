use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

use octoii_core::permissions::Writes;

use crate::{Error, Result};

pub(crate) struct ConfinedWorkspace<E> {
    pub(crate) executor: E,
    pub(crate) root: Option<PathBuf>,
}

impl<E> ConfinedWorkspace<E> {
    pub(crate) fn root(&self) -> Result<&Path> {
        self.root.as_deref().ok_or(Error::Missing("workspace"))
    }
}

pub(crate) struct Workspace<E> {
    pub(crate) confined: Rc<ConfinedWorkspace<E>>,
    pub(crate) unrestricted: Option<Rc<E>>,
}

impl<E> Workspace<E> {
    pub(crate) fn root(&self) -> Result<&Path> {
        self.confined.root()
    }

    pub(crate) fn executor(&self, writes: Writes) -> Result<&E> {
        match writes {
            Writes::Workspace => Ok(&self.confined.executor),
            Writes::Anywhere => self.unrestricted.as_deref().ok_or_else(|| {
                Error::Denied("this embedder has no unrestricted execution capability".into())
            }),
        }
    }
}
