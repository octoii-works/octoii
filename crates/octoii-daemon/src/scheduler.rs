//! Multi-thread leases and always-on observers belong to the host.
use crate::{Result, WebhookInbox, observer::GitHubObserver};
use octoii_runtime::Node;
use std::{collections::BTreeSet, rc::Rc, time::Duration};
use tokio::task::{JoinSet, LocalSet};

pub struct Daemon {
    node: Rc<Node>,
}
impl Daemon {
    pub fn new(node: Rc<Node>) -> Self {
        Self { node }
    }
    pub async fn run(self) -> Result<()> {
        LocalSet::new().run_until(self.serve(None)).await
    }
    pub async fn run_with_webhooks(self, inbox: WebhookInbox) -> Result<()> {
        LocalSet::new().run_until(self.serve(Some(inbox))).await
    }
    async fn serve(self, mut webhooks: Option<WebhookInbox>) -> Result<()> {
        let mut running = BTreeSet::new();
        let mut workers = JoinSet::new();
        let mut pollers = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let observer = GitHubObserver::new()?;
        let mut poll = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                _=tick.tick()=>{for summary in self.node.profile().threads().await? {if summary.archived||!running.insert(summary.id.clone()){continue;}let node=Rc::clone(&self.node);workers.spawn_local(async move {let result=node.run_thread(&summary.id).await;(summary.id,result)});}},
                _=poll.tick(),if pollers.is_empty()=>{
                    let node=Rc::clone(&self.node);let observer=observer.clone();
                    pollers.spawn_local(async move {
                        for summary in node.profile().threads().await? {
                            let scope=node.open_thread(&summary.id).await?;
                            for signal in observer.poll(node.profile(),&scope.scope).await? {node.deliver_signal(signal).await?;}
                        }
                        Ok::<(),crate::Error>(())
                    });
                },
                Some(result)=pollers.join_next(),if !pollers.is_empty()=>{match result {Ok(Ok(()))=>{},Ok(Err(error))=>tracing::warn!(%error,"watch observer stopped this pass"),Err(error)=>tracing::warn!(%error,"watch observer task failed")}},
                request=crate::webhook::next(&mut webhooks)=>{let Some(request)=request else{webhooks=None;continue;};let accepted=self.webhook(request.event).await;let _=request.accepted.send(accepted.is_ok());},
                Some(result)=workers.join_next(),if !workers.is_empty()=>{let(id,result)=result.map_err(std::io::Error::other)?;running.remove(&id);if let Err(error)=result {tracing::warn!(%error,"thread worker stopped");}}
            }
        }
    }
    async fn webhook(&self, event: serde_json::Value) -> Result<()> {
        for signal in crate::webhook::matched_signals(self.node.profile(), event).await? {
            self.node.deliver_signal(signal).await?;
        }
        Ok(())
    }
}
