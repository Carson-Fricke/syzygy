//! Resolve configuration at tool admission and record tool-initiated changes.
use super::*;

impl crate::ToolContext {
    /// A single-purpose provider request on the same admitted binding.
    /// The caller supplies just its task, never the chat's transcript.
    pub fn hosted(
        &self,
        ability: syzygy_runtime_contracts::model::ProviderTool,
        task: String,
    ) -> Result<String, crate::ToolError> {
        use syzygy_runtime_contracts::model::{Frame, ModelItem, RequestOptions};
        let saved = self.configuration().map_err(|e| e.to_string())?;
        let offer = saved.last_request.as_ref().ok_or("missing tool request")?;
        if !offer
            .provider_model
            .support
            .provider_tools
            .contains(&ability.kind())
        {
            return Err("The selected model does not support this hosted tool.".into());
        }
        let conversation = self
            .engine
            .conversation(&self.conversation)
            .map_err(|e| e.to_string())?;
        let host = self.engine.host();
        let resources = host
            .resources(&conversation, Some(&saved))
            .map_err(|e| e.to_string())?;
        resources.policy.check_actor(&resources.actor)?;
        let model = resources
            .providers
            .get(&offer.resolved.binding)
            .ok_or("missing admitted provider")?;
        let options = RequestOptions {
            provider_model: Some(Arc::new(offer.provider_model.clone())),
            cancellation: model.options.cancellation.clone(),
            provider_tools: vec![ability],
            ..Default::default()
        };
        host.reserve_request(&conversation)
            .map_err(|e| e.to_string())?;
        let key = format!("hosted:{}", self.idempotency_key);
        let record = |id: String, kind: &str, body: Value| -> Result<(), crate::ToolError> {
            let entry = NewEntry::new(id, kind, body);
            self.engine
                .log()
                .append(
                    self.engine.workspace(),
                    &[Write {
                        conversation: &self.conversation,
                        after: None,
                        entries: &[entry],
                    }],
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        };
        record(
            key.clone(),
            "hosted.request",
            json!({"call_id":self.call_id,"invocation":self.invocation,
            "model":offer.provider_model.id,"tool":self.tool}),
        )?;
        let result = (|| {
            let stream = model.provider.request(&[ModelItem::user(task)], &options)?;
            for frame in stream {
                if let Frame::Completed(reply) = frame? {
                    return Ok(reply);
                }
            }
            Err(syzygy_runtime_contracts::model::ProviderError::invalid(
                "Hosted tool returned no completed answer.",
            ))
        })();
        let (ok, usage, status) = match &result {
            Ok(reply) => (true, &reply.usage, None),
            Err(error) => (false, &error.usage, error.status),
        };
        record(
            format!("{key}:end"),
            "hosted.result",
            json!({"request":key,"call_id":self.call_id,"ok":ok,"usage":usage,"status":status,
           "cancelled":options.cancellation.as_ref().is_some_and(|signal|signal.cancelled())}),
        )?;
        result
            .map(|reply| reply.text)
            .map_err(|error| error.to_string().into())
    }

    /// The request's configuration at admission, independent of later changes.
    pub fn configuration(&self) -> Result<Configuration, Error> {
        let model = self
            .engine
            .log()
            .read(
                &Query::conversation(&self.workspace, &self.conversation)
                    .ids(&[&crate::ids::model(&self.invocation)]),
            )?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(self.invocation.clone()))?;
        let request: crate::read::RequestStart = record(model.body)?;
        self.engine
            .request_configuration(&self.conversation, request.through)
    }

    fn workspace_update(
        &self,
        path: std::path::PathBuf,
        git: bool,
    ) -> Result<(Configuration, Facts), Error> {
        let current = self.engine.configuration_at(&self.conversation, u64::MAX)?;
        if self.configuration()?.facts.workspace != current.facts.workspace {
            return Err(Error::Conflict("workspace changed during the call".into()));
        }
        let mut next = current.facts.clone();
        next.workspace = path;
        next.git = git;
        Ok((current, next))
    }

    /// Persist a safe working directory before an effect that can invalidate
    /// the old one. A concurrent update must be observed before proceeding.
    pub fn leave_workspace(&self, path: std::path::PathBuf, git: bool) -> Result<(), Error> {
        let (current, next) = self.workspace_update(path, git)?;
        self.engine
            .record_facts(&self.conversation, current.position, next)
    }

    /// Commit a workspace switch with the tool result. Other settings,
    /// especially the permission mode, are taken from the current log.
    pub fn change_workspace(
        &self,
        path: std::path::PathBuf,
        git: bool,
    ) -> Result<crate::Append, Error> {
        let (current, next) = self.workspace_update(path, git)?;
        let delta = change(&next, Some(&current.facts));
        Ok(crate::Append {
            conversation: self.conversation.clone(),
            entries: vec![NewEntry::new(
                format!("fact:{}", self.idempotency_key),
                FACT,
                json!(delta),
            )],
        })
    }
}
