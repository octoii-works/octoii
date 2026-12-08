use std::{io, time::Duration};

use crate::{
    exec::{
        FETCH_TAG, ProcManager, RELEASE_TAG, browser_port::HOST_PORT_TAG,
        host_browser::HOST_BROWSER_TAG,
    },
    peer_mesh::transport::ExecConnection,
};

const FIRST_REQUEST_LIMIT: Duration = Duration::from_secs(15);

enum Ingress<'a> {
    Browser(&'a [u8]),
    BrowserPort(&'a [u8]),
    Release(&'a [u8]),
    Artifact(&'a [u8]),
    Exec,
}

impl<'a> Ingress<'a> {
    fn classify(first: &'a [u8]) -> Self {
        if let Some(query) = first.strip_prefix(HOST_BROWSER_TAG) {
            Self::Browser(query)
        } else if let Some(query) = first.strip_prefix(HOST_PORT_TAG) {
            Self::BrowserPort(query)
        } else if let Some(request) = first.strip_prefix(RELEASE_TAG) {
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
            Ingress::Browser(query) => self.serve_host_browser(connection, query).await,
            Ingress::BrowserPort(query) => self.serve_browser_port(connection, query).await,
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
            matches!(Ingress::classify(&frame(HOST_BROWSER_TAG)), Ingress::Browser(query) if query == payload)
        );
        assert!(
            matches!(Ingress::classify(&frame(HOST_PORT_TAG)), Ingress::BrowserPort(query) if query == payload)
        );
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
