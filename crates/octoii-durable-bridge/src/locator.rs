use octoii_durable_contract::ObjectId;
use octoii_durable_object::{
    BoxFuture, MaybeSend, MaybeSync, ObjectError, ObjectLocation, ObjectLocator,
};
use octoii_e2ee::ScopeId;

/// Stable scope identity with length-delimited tenant, namespace, and object key.
pub fn scope_id(tenant: &str, id: &ObjectId) -> ScopeId {
    let mut hash = blake3::Hasher::new_derive_key("siphon/v1/octoii-object");
    for part in [tenant, &id.namespace, &id.key] {
        let bytes = part.as_bytes();
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let mut id = [0; 16];
    id.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    ScopeId(id)
}

type Placement = Result<ObjectLocation, ObjectError>;
type LocalResolver = fn(ScopeId) -> Placement;

/// Resolves a tenant's object IDs via the host's scope placement table.
pub struct SiphonObjectLocator<F = LocalResolver> {
    tenant: String,
    lookup: F,
}

impl SiphonObjectLocator {
    pub fn local(tenant: impl Into<String>) -> Self {
        Self::new(tenant, |_| Ok(ObjectLocation::Local))
    }
}

impl<F> SiphonObjectLocator<F> {
    pub fn new(tenant: impl Into<String>, lookup: F) -> Self {
        Self {
            tenant: tenant.into(),
            lookup,
        }
    }

    pub fn scope_id(&self, id: &ObjectId) -> ScopeId {
        scope_id(&self.tenant, id)
    }
}

impl<F> ObjectLocator for SiphonObjectLocator<F>
where
    F: Fn(ScopeId) -> Placement + MaybeSend + MaybeSync + 'static,
{
    fn locate<'a>(&'a self, id: &'a ObjectId) -> BoxFuture<'a, Placement> {
        let location = (self.lookup)(self.scope_id(id));
        Box::pin(async move { location })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_keeps_tenant_and_object_boundaries_distinct() {
        let first = ObjectId::new("a", "b:c");
        let second = ObjectId::new("a:b", "c");
        let id = scope_id("tenant", &first);
        assert_eq!(id, scope_id("tenant", &first));
        assert_ne!(id, scope_id("tenant", &second));
        assert_ne!(id, scope_id("another", &first));
        assert_ne!(
            scope_id("ab", &ObjectId::new("c", "")),
            scope_id("a", &ObjectId::new("bc", ""))
        );
    }
}
