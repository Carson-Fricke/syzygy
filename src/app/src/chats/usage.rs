//! Account activity in one chat or across the application's saved history.
use runtime::{
    contracts::model::{Account, ProviderBinding},
    engine::read::{AccountTotals, RequestUsage},
};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(crate) struct Activity {
    pub total: AccountTotals,
    pub models: BTreeMap<String, AccountTotals>,
}

impl super::Chats {
    /// Read each conversation's own requests once, including agents, without
    /// replaying inherited history or loading prompts and tool results.
    pub(crate) fn account_activity(
        &self,
        account: &Account,
    ) -> Result<Activity, runtime::engine::Error> {
        use runtime::{engine::kinds::MODEL, storage::Query};
        let mut result = Activity::default();
        let conversations = Query::workspace(self.engine.workspace())
            .kinds(&[MODEL])
            .omit_bodies(&[MODEL])
            .per_conversation();
        for chat in self.engine.log().read(&conversations)? {
            let usage = RequestUsage::history(&self.engine, &chat.conversation)?;
            for (binding, totals) in usage.by_binding() {
                if binding.account() == *account {
                    result.total.merge(totals);
                    result
                        .models
                        .entry(binding.model_id.clone())
                        .or_default()
                        .merge(totals);
                }
            }
        }
        Ok(result)
    }
}

pub(crate) struct Participant<'a> {
    pub usage: &'a RequestUsage,
    pub fallback: Option<&'a ProviderBinding>,
    pub active: bool,
    pub role: &'a str,
}

pub(crate) struct Group {
    pub binding: ProviderBinding,
    pub roles: Vec<String>,
    pub models: Vec<String>,
    pub totals: AccountTotals,
}

/// Keep the primary first, then follow tree order. Never key by a model,
/// a visual label or a credential. Switching models can share a quota.
pub(crate) fn group(participants: &[Participant<'_>]) -> Vec<Group> {
    let mut positions = HashMap::<Account, usize>::new();
    let mut groups = vec![];
    for actor in participants.iter().filter(|actor| actor.active) {
        let Some(binding) = actor.usage.active().or(actor.fallback) else {
            continue;
        };
        let pos = *positions.entry(binding.account()).or_insert_with(|| {
            groups.push(Group {
                binding: binding.clone(),
                roles: vec![],
                models: vec![],
                totals: AccountTotals::default(),
            });
            groups.len() - 1
        });
        let group = &mut groups[pos];
        group.roles.push(actor.role.to_owned());
        if !group.models.contains(&binding.model_id) {
            group.models.push(binding.model_id.clone());
        }
    }
    for actor in participants {
        for (binding, totals) in actor.usage.by_binding() {
            if let Some(&i) = positions.get(&binding.account()) {
                groups[i].totals.merge(totals);
            }
        }
    }
    groups
}
