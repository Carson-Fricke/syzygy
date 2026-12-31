//! Audit the optional evidence selection for a checkpoint.
use super::*;

impl Turn<'_> {
    /// Ask the host's evidence ranker which retiring groups to keep
    /// verbatim. The request is audited before it is sent; a failed or
    /// unusable selection is a notice, and nothing is kept.
    pub(super) fn select(
        &mut self,
        plan: &Plan<'_>,
        summary: &str,
        focus: &str,
        policy: &ContextPolicy,
    ) -> Result<Vec<String>, Error> {
        let engine = self.engine;
        let Some(ranker) = engine.host().evidence_ranker(&self.conversation) else {
            return Ok(Vec::new());
        };
        // The previous summary is not evidence.
        let skip = usize::from(matches!(plan.span.first(), Some(Unit::Summary(_))));
        let messages: Vec<&StoredMessage> = plan.span[skip..]
            .iter()
            .filter_map(|unit| unit.message())
            .collect();
        let (links, costs) = (&plan.links[skip..], &plan.costs[skip..]);
        let groups = group_ranges(links);
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let exchanges: Vec<Vec<SessionMessage>> = groups
            .iter()
            .map(|&(start, stop)| {
                messages[start..stop]
                    .iter()
                    .map(|message| context::evidence(message, engine.host()))
                    .collect()
            })
            .collect();
        let invocation = format!("{summary}:evidence");
        let unselected = |why: &str| {
            let mut result = Map::new();
            result.insert("evidence_selection_failure".into(), why.into());
            notice(
                format!("notice:evidence:{summary}"),
                UNSELECTED.into(),
                Some(result),
            )
        };
        let Ok(request) = ranker.request(&exchanges, focus) else {
            self.write(&[unselected("unavailable")?], &[])?;
            return Ok(Vec::new());
        };
        let ids: Vec<Vec<&str>> = exchanges
            .iter()
            .map(|group| group.iter().map(SessionMessage::message_id).collect())
            .collect();
        let start = RequestStart {
            contract: None,
            invocation: invocation.clone(),
            through: plan.boundary.1,
            snapshot: format!(
                "sha256:{:x}",
                Sha256::digest(canonical_json(&request).as_bytes())
            ),
            profile: String::new(),
            binding: syzygy_runtime_contracts::model::ProviderBinding {
                provider: String::new(),
                account: String::new(),
                model_id: String::new(),
            },
            purpose: Some(EVIDENCE.into()),
            detail: Some(json!({"request": request, "groups": ids})),
            audit: None,
        };
        if !self.claim(entries::model_start(&start))? {
            return Ok(Vec::new());
        }
        let ranked = ranker.rank(&request);
        let selected = ranked
            .as_ref()
            .ok()
            .and_then(|ranked| selected_items(links, costs, ranked, policy.evidence_tokens));
        let retained: Vec<String> = selected
            .iter()
            .flatten()
            .map(|&index| messages[index].id().to_owned())
            .collect();
        let mut end = RequestEnd::new(&invocation, RequestOutcome::Completed);
        let mut own = Vec::new();
        match (&ranked, &selected) {
            (Ok(ranked), Some(_)) => {
                end.detail = Some(json!({"ranked": ranked, "retained": retained}));
            }
            (Ok(ranked), None) => {
                end.outcome = RequestOutcome::Failed;
                end.failure = Some(Failure::from(
                    json!({"kind": "evidence_selection_failed", "reason": "invalid_selection"}),
                ));
                end.detail = Some(json!({"ranked": ranked}));
                own.push(unselected("invalid_selection")?);
            }
            (Err(_), _) => {
                end.outcome = RequestOutcome::Failed;
                end.failure = Some(Failure::from(
                    json!({"kind": "evidence_selection_failed", "reason": "unavailable"}),
                ));
                own.push(unselected("unavailable")?);
            }
        }
        own.insert(0, entries::model_end(&end));
        self.write(&own, &[])?;
        Ok(retained)
    }
}
