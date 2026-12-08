use std::{io, time::Duration};

use crate::{
    exec::{FETCH_TAG, ProcManager},
    peer_mesh::{transport::ExecConnection, upgrade::RELEASE_TAG},
};

const FIRST_REQUEST_LIMIT: Duration = Duration::from_secs(15);

enum Ingress<'a> {
    Release(&'a [u8]),
    Artifact(&'a [u8]),
    Exec,
}

impl<'a> Ingress<'a> {
    fn classify(first: &'a [u8]) -> Self {
        if let Some(request) = first.strip_prefix(RELEASE_TAG) {
            Self::Release(request)
        } else if let Some(query) = first.strip_prefix(FETCH_TAG) {
            Self::Artifact(query)
        } else {
            Self::Exec
        }
    }
}

impl ProcManager {
    pub(crate) async fn receive_exec(&self, mut connection: ExecConnection) -> io::Result<()> {
        let Ok(first) = tokio::time::timeout(FIRST_REQUEST_LIMIT, connection.recv()).await else {
            return Ok(());
        };
        let Some(first) = first.map_err(io::Error::other)? else {
            return Ok(());
        };
        match Ingress::classify(&first) {
            Ingress::Release(request) => self.serve_release(connection, request).await,
            Ingress::Artifact(query) => self.serve_artifact(connection, query).await,
            Ingress::Exec => self.serve_exec_frames(connection, first).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_only_complete_service_tags() {
        let payload = b"request";
        let frame = |tag: &[u8]| [tag, payload].concat();
        assert!(
            matches!(Ingress::classify(&frame(RELEASE_TAG)), Ingress::Release(query) if query == payload)
        );
        assert!(
            matches!(Ingress::classify(&frame(FETCH_TAG)), Ingress::Artifact(query) if query == payload)
        );
        assert!(matches!(
            Ingress::classify(&frame(&RELEASE_TAG[..RELEASE_TAG.len() - 1])),
            Ingress::Exec
        ));
    }
}
