// Approval decisions: D9 routing, explicit and latest-card settles, expiry,
// the session-allow set. Split from runtime.rs (moves only).
//
// Every answer to the engine goes through its ask's shape (core
// `is_permission_ask`): only the engine's fixed allow/always/deny triple is
// a permission ask, the one kind a grant may answer. Any other ask (the
// engine's continue/stop session guards, a checkpoint confirmation, an MCP
// elicitation) is answered once, by its own options.
use super::delegate;
use super::events::rt_maybe_idle;
use super::*;
use ka_agent_core::approval::{NOT_A_PERMISSION_ASK, is_permission_ask};
use ka_agent_core::{ApprovalDecision, ApprovalId, ApprovalKind, ApprovalStatus, Principal};

/// The engine ask behind pending approval `id`, when its worker still
/// waits for an answer: a delegate child's (`runtime/delegate.rs`: the
/// registry, answered through the child's own port) or the session's own
/// worker's. The two halves every settle needs — the ask id and the port.
pub(super) fn ask_target(
    sh: &Shared,
    st: &UserHandle,
    id: &ApprovalId,
) -> Option<(String, Arc<PortSession>)> {
    if let Some(ask) = delegate::registered_ask(sh, id) {
        return Some((ask.ask_id, ask.port));
    }
    let g = st.lock();
    let live = g.live.as_ref()?;
    let ask = live.pending_asks.get(id)?;
    Some((ask.clone(), Arc::clone(&live.port)))
}

/// The identity of a gated call for "allow for this session": the exact
/// question and detail the operator saw.
pub(super) fn session_allow_key(question: &str, detail: Option<&str>) -> String {
    format!("{question}\n{}", detail.unwrap_or(""))
}

/// The options of the engine ask behind `approval`. Empty for an intent
/// card, which has no engine ask.
pub(super) fn ask_options(approval: &Approval) -> &[String] {
    match &approval.kind {
        ApprovalKind::KaAsk { options, .. } => options,
        ApprovalKind::Intent { .. } => &[],
    }
}

/// Answer one pending engine ask and never guess an index: the decision
/// maps through the ask's own options
/// ([`ApprovalDecision::ka_choice_for`]), and a decision that ask cannot
/// express ends the cycle instead — the engine takes an index as it comes,
/// so a wrong one accepts a real option. Fail closed.
pub(super) async fn answer_ask(
    port: &PortSession,
    ask_id: String,
    decision: ApprovalDecision,
    options: &[String],
) -> Result<(), PortError> {
    match decision.ka_choice_for(options) {
        Some(choice) => port.answer(ask_id, choice).await,
        None => port.abort().await,
    }
}

/// The engine ask a settle answers: its id, its own options and the worker
/// that posed it — what `answer` needs to send the right index through the
/// right port — and the turn it belongs to (a checkpoint row's when no
/// card exists).
pub(super) struct PendingAsk<'a> {
    pub(super) id: &'a str,
    pub(super) options: &'a [String],
    pub(super) port: &'a Arc<PortSession>,
    pub(super) turn: TurnId,
}

impl Runtime {
    /// Whether `who` may decide `approval`: the admin always; the acting user
    /// iff the card is theirs and was not escalated (D9); nobody else.
    pub fn may_decide(&self, approval: &Approval, who: &Principal) -> Result<(), String> {
        if who.is_admin() {
            return Ok(());
        }
        if approval.escalated {
            return Err("that action was escalated to the admin".to_string());
        }
        if approval.username.as_deref() != Some(who.username.as_str()) {
            return Err("that approval belongs to another user".to_string());
        }
        Ok(())
    }

    /// Re-authorize at execute time (D9): the user still exists, is enabled,
    /// and their role is still configured. A revoked actor turns an approved
    /// intent into a denial with an `approval.stale` audit row.
    fn reauthorize(&self, approval: &Approval) -> Result<(), String> {
        let Some(username) = approval.username.as_deref() else {
            return Ok(());
        };
        let user = self
            .sh
            .store
            .get_user(username)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("user {username} no longer exists"))?;
        if user.disabled {
            return Err(format!("{username} is disabled"));
        }
        if user.role != ka_agent_core::ADMIN_ROLE && self.role_spec(&user.role).is_none() {
            return Err(format!("role {:?} is no longer configured", user.role));
        }
        Ok(())
    }

    /// How the approval a card's button names ended: a card carries the
    /// last twelve characters of its approval's id, and a press can
    /// outlive the decision. `None` when no approval of `who`'s ends so.
    pub fn approval_ending_with(&self, who: &Principal, suffix: &str) -> Option<Approval> {
        self.sh
            .store
            .approvals_ending_with(&who.username, suffix, 1)
            .ok()?
            .into_iter()
            .next()
    }

    /// An approval's status, when its row exists.
    pub fn approval_status(&self, id: &str) -> Option<ApprovalStatus> {
        self.sh
            .store
            .get_approval(&ApprovalId(id.to_string()))
            .ok()
            .map(|a| a.status)
    }

    /// Decide a pending approval: answer the engine ask and audit (SEED
    /// §5.5: single-use).
    pub async fn decide(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
        source: &str,
    ) -> Result<(), Error> {
        let who = self
            .principal_for_source(source)
            .ok_or_else(|| Error::Refused("unlinked sender".into()))?;
        let id = ApprovalId(approval_id.to_string());
        let row = self
            .sh
            .store
            .get_approval(&id)
            .map_err(|_| Error::UnknownApproval(approval_id.to_string()))?;
        if let Err(reason) = self.may_decide(&row, &who) {
            let mut rec = AuditRecord::new(
                source,
                audit_actions::APPROVAL_DECIDE,
                approval_id,
                Some(format!("refused: {reason}")),
            )
            .with_role(&who.role)
            .with_user(&who.username);
            let _ = self.sh.store.append_audit(&mut rec);
            return Err(Error::Refused(if who.is_admin() {
                "approvals are decided by the admin role".into()
            } else {
                format!("approvals are decided by the admin role ({reason})")
            }));
        }
        // `always` grants; a grant only exists on a permission ask. An ask
        // with its own options is answered once, by its options.
        if decision == ApprovalDecision::Always && !is_permission_ask(ask_options(&row)) {
            return Err(Error::Refused(NOT_A_PERMISSION_ASK.into()));
        }
        // Re-authorization at execute time (D9): withdrawn access voids a
        // queued approval instead of executing it. The asking worker gets its
        // deny too, or its turn never settles (pending asks disarm the
        // watchdog and the idle transition).
        if let Err(reason) = self.reauthorize(&row) {
            let asking = row.username.clone().unwrap_or_else(|| who.username.clone());
            if let Some(st) = self.user_handle(&asking)
                && let Some((ask_id, port)) = ask_target(&self.sh, &st, &id)
            {
                self.disarm_ask(&st, &id);
                answer_ask(&port, ask_id, ApprovalDecision::Deny, ask_options(&row))
                    .await
                    .ok();
            }
            self.sh
                .store
                .decide_approval(&id, ApprovalStatus::Denied, ka_agent_core::now_ms())?;
            let mut rec = AuditRecord::new(
                "runtime",
                audit_actions::APPROVAL_STALE,
                approval_id,
                Some(reason.clone()),
            )
            .with_role(&who.role)
            .with_user(&who.username);
            let _ = self.sh.store.append_audit(&mut rec);
            let mut note = AuditRecord::new(
                "runtime",
                audit_actions::APPROVAL_DECIDE,
                approval_id,
                Some(format!("denied: {reason}")),
            )
            .with_user(&who.username);
            let _ = self.sh.store.append_audit(&mut note);
            self.sh.emit(AgentEvent::ApprovalSettled {
                id: approval_id.to_string(),
                status: format!("{:?}", ApprovalStatus::Denied),
            });
            return Err(Error::Refused(format!(
                "denied: {reason} — the approval no longer applies"
            )));
        }
        // The ask lives in the asking user's live worker — or in a delegate
        // child of that user's session, behind the registry.
        let asking = row.username.clone().unwrap_or_else(|| who.username.clone());
        let st = match self.user_handle(&asking) {
            Some(st) => st,
            None => return Err(Error::UnknownApproval(approval_id.to_string())),
        };
        let Some((ask_id, port)) = ask_target(&self.sh, &st, &id) else {
            return Err(Error::UnknownApproval(approval_id.to_string()));
        };
        // Deny-on-expiry is an invariant, not a schedule: a decision that
        // arrives between the TTL and the next sweep must not allow the ask.
        if row.status == ApprovalStatus::Pending && ka_agent_core::now_ms() >= row.expires_at_ms {
            return Err(Error::UnknownApproval(approval_id.to_string()));
        }
        let status = match decision {
            ApprovalDecision::Allow | ApprovalDecision::Always => ApprovalStatus::Approved,
            ApprovalDecision::Deny => ApprovalStatus::Denied,
        };
        if status == ApprovalStatus::Denied {
            // Settled before the engine is released, exactly like an allow
            // ([`Self::answer_allow`]): a worker that has its deny can
            // finish its turn at once, and the turn's finish must not find
            // the ask still pending — the orphan-ask deny would answer it a
            // second time.
            self.sh
                .store
                .decide_approval(&id, status, ka_agent_core::now_ms())?;
            self.audit_for(
                &who,
                audit_actions::APPROVAL_DECIDE,
                approval_id,
                Some(format!("{decision:?}")),
            )?;
            self.sh.emit(AgentEvent::ApprovalSettled {
                id: approval_id.to_string(),
                status: format!("{status:?}"),
            });
            self.disarm_ask(&st, &id);
            // On an answer error the deny is recorded and the engine's own
            // ask expiry declines it: fail closed, as for Allow.
            answer_ask(&port, ask_id, decision, ask_options(&row)).await?;
            return Ok(());
        }
        // The one Allow settle site: every allow-class path — an operator
        // `/y`, the session-allow set, a durable rule — settles through
        // [`Runtime::answer_allow`] and nowhere else.
        // The audit label names what the engine received: on an ask with
        // its own options, `Allow` accepted one concrete value.
        let options = ask_options(&row);
        let label = match (decision, options.first()) {
            (ApprovalDecision::Allow, Some(first)) if !is_permission_ask(options) => {
                format!("{decision:?} (first option: {first:?})")
            }
            _ => format!("{decision:?}"),
        };
        self.answer_allow(
            &st,
            &who,
            Some((&row, status)),
            PendingAsk {
                id: ask_id.as_str(),
                options,
                port: &port,
                turn: row.turn.clone(),
            },
            &label,
            source,
        )
        .await
    }

    /// Take `id` down from where a settle site looks for it: no longer a
    /// pending ask of `st`'s live worker, no longer a delegate's, and the
    /// session back from waiting for it.
    fn disarm_ask(&self, st: &UserHandle, id: &ApprovalId) {
        {
            let mut g = st.lock();
            if let Some(live) = g.live.as_mut() {
                live.pending_asks.remove(id);
            }
            if g.session.status == SessionStatus::AwaitingApproval {
                let from = g.session.status;
                g.session
                    .transition(SessionStatus::Running)
                    .map_err(|t| illegal_session(from, t))
                    .ok();
            }
        }
        delegate::forget_ask(&self.sh, id, true);
    }

    /// The single Allow settle site (v4 B7): answer the ask Allow, settle
    /// the approval row when there is one, audit with a caller label, and
    /// return the session to Running. `approval` is `None` for asks
    /// answered before any card existed (the session-allow set), `ask` is
    /// the engine ask being answered — allow is index 0 on every shape —
    /// and the label names the path (`Allow`, `Allow (session)`,
    /// `Allow (rule …)`) in the audit row.
    pub(super) async fn answer_allow(
        &self,
        st: &UserHandle,
        who: &Principal,
        approval: Option<(&Approval, ApprovalStatus)>,
        ask: PendingAsk<'_>,
        label: &str,
        source: &str,
    ) -> Result<(), Error> {
        let approval_id = approval
            .map(|(row, _)| row.id.to_string())
            .unwrap_or_else(|| ask.id.to_string());
        // B1: the checkpoint net — snapshot the workspace before the
        // write this Allow releases. The engine is blocked on the ask,
        // so the workspace is quiescent and the snapshot cannot race
        // it. A failed snapshot never vetoes the write.
        {
            // A delegate's row carries the child's turn id, under the
            // parent's session.
            let session = st.lock().session.clone();
            let turn = approval
                .map(|(row, _)| row.turn.clone())
                .unwrap_or_else(|| ask.turn.clone());
            self.checkpoint_before_allow(who, &session, &turn, approval.map(|(row, _)| row));
        }
        // Everything settles BEFORE the engine is released: `port.answer`
        // unblocks the worker at once, and the very next event can be the
        // cycle's next ask — it must find the session already back in
        // Running (the orphan-ask deny of the 2026-11 wedge would
        // otherwise eat it). On an answer error the row is settled but
        // the engine ask expires into its own deny (fail closed).
        let id = ApprovalId(approval_id.clone());
        if let Some((row, status)) = approval {
            self.sh
                .store
                .decide_approval(&row.id, status, ka_agent_core::now_ms())?;
            self.sh.emit(AgentEvent::ApprovalSettled {
                id: row.id.to_string(),
                status: format!("{status:?}"),
            });
        }
        let mut rec = AuditRecord::new(
            source,
            audit_actions::APPROVAL_DECIDE,
            &approval_id,
            Some(label.to_string()),
        )
        .with_role(&who.role)
        .with_user(&who.username);
        self.sh.store.append_audit(&mut rec)?;
        {
            let mut g = st.lock();
            if let Some(live) = g.live.as_mut() {
                live.pending_asks.remove(&id);
            }
            if g.session.status == SessionStatus::AwaitingApproval {
                let from = g.session.status;
                g.session
                    .transition(SessionStatus::Running)
                    .map_err(|t| illegal_session(from, t))?;
            }
        }
        delegate::forget_ask(&self.sh, &id, false);
        answer_ask(
            ask.port,
            ask.id.to_string(),
            ApprovalDecision::Allow,
            ask.options,
        )
        .await?;
        Ok(())
    }

    /// "Allow for this session": allow this approval and every identical one
    /// (same question and detail) until `/new`. A permission ask only — any
    /// other ask is answered once, by its options. Terminal and web only —
    /// the caller enforces the surface.
    pub async fn decide_for_session(&self, approval_id: &str, source: &str) -> Result<(), Error> {
        let who = self
            .principal_for_source(source)
            .ok_or_else(|| Error::Refused("unlinked sender".into()))?;
        let approval = self
            .sh
            .store
            .get_approval(&ApprovalId(approval_id.to_string()))
            .map_err(|_| Error::UnknownApproval(approval_id.to_string()))?;
        // Refused before anything is remembered: a session-allow is a
        // grant, and only a permission ask can carry one.
        if let ApprovalKind::KaAsk {
            question, detail, ..
        } = &approval.kind
        {
            // The engine's question, never a delegate's card prefix over it.
            let question = delegate::engine_question(question);
            if !is_permission_ask(ask_options(&approval)) {
                return Err(Error::Refused(NOT_A_PERMISSION_ASK.into()));
            }
            if ka_agent_core::TaskContract::is_contract_ask(question) {
                return Err(Error::Refused(
                    ka_agent_core::TaskContract::NOT_A_GRANT.into(),
                ));
            }
            if let Some(st) = self.user_handle(&who.username) {
                let key = session_allow_key(question, detail.as_deref());
                st.lock().session_allow.insert(key);
            }
        }
        self.decide(approval_id, ApprovalDecision::Allow, source)
            .await
    }

    /// `/y <id> always` (v4 B7/B8): settle this ask Allow and persist a
    /// durable rule that answers matching future asks without a card —
    /// in the ACTING user's partition, scoped to the creation mode and
    /// looser. Terminal and web only — the caller enforces the surface.
    /// Returns the rule text for the reply.
    pub async fn decide_always(&self, approval_id: &str, source: &str) -> Result<String, Error> {
        let who = self
            .principal_for_source(source)
            .ok_or_else(|| Error::Refused("unlinked sender".into()))?;
        let row = self
            .sh
            .store
            .get_approval(&ApprovalId(approval_id.to_string()))
            .map_err(|_| Error::UnknownApproval(approval_id.to_string()))?;
        if let Err(reason) = self.may_decide(&row, &who) {
            return Err(Error::Refused(format!(
                "approvals are decided by the admin role ({reason})"
            )));
        }
        if row.escalated {
            return Err(Error::Refused(
                "escalated cards stay the operator's call — a rule must be self-scope".into(),
            ));
        }
        let ApprovalKind::KaAsk {
            question, detail, ..
        } = &row.kind
        else {
            return Err(Error::Refused("only engine asks can become rules".into()));
        };
        // The engine's question: a rule keys on the ask, never on the
        // delegate child whose card carried it.
        let question = delegate::engine_question(question);
        // A rule is a grant: it answers permission asks only.
        if !is_permission_ask(ask_options(&row)) {
            return Err(Error::Refused(NOT_A_PERMISSION_ASK.into()));
        }
        // A contract asks every time on purpose: no rule answers it.
        if ka_agent_core::TaskContract::is_contract_ask(question) {
            return Err(Error::Refused(
                ka_agent_core::TaskContract::NOT_A_GRANT.into(),
            ));
        }
        // The rule lands in the asking user's partition (a member's card an
        // admin approved still writes the member's rule, never the
        // admin's), and carries the asking user's effective mode.
        let subject = row.username.clone().unwrap_or_else(|| who.username.clone());
        let last_call = self.ask_last_call(&row);
        let shape = ka_agent_core::rules::RuleShape::for_ask(
            question,
            detail.as_deref(),
            last_call.as_ref().map(|(t, d)| (t.as_str(), d.as_str())),
        );
        shape.validate().map_err(Error::Refused)?;
        let mode = self.effective_mode_for(&subject);
        let rule = ka_agent_core::rules::Rule {
            id: ka_agent_core::RuleId::generate().0,
            subject,
            shape: shape.clone(),
            mode: mode.clone(),
            from_approval: Some(approval_id.to_string()),
            created_ms: ka_agent_core::now_ms(),
        };
        if !rule.passes_cases() {
            return Err(Error::Refused(
                "the rule's own test cases failed — nothing stored".into(),
            ));
        }
        let label = rule.shape.label();
        self.sh.store.insert_rule(&rule)?;
        self.audit_for(
            &who,
            audit_actions::RULE_ADD,
            &rule.id,
            Some(format!("from approval {approval_id}: {label}")),
        )?;
        self.decide(approval_id, ApprovalDecision::Allow, source)
            .await?;
        Ok(format!(
            "rule added — {label} · fires in {mode} and more permissive modes"
        ))
    }

    /// The engine's last (tool, argument summary) call on the asking
    /// user's live worker — the shape ladder's input.
    fn ask_last_call(&self, approval: &Approval) -> Option<(String, String)> {
        // A delegate's ask carries the call its own child made.
        if let Some(ask) = delegate::registered_ask(&self.sh, &approval.id) {
            return ask.last_call;
        }
        let asking = approval
            .username
            .clone()
            .unwrap_or_else(|| ka_agent_core::OPERATOR_USER.to_string());
        self.user_handle(&asking)
            .and_then(|st| st.lock().live.as_ref().and_then(|l| l.last_call.clone()))
    }

    /// The options of the engine ask behind approval `id` — what a settle
    /// that only holds the id (the expiry sweep, an orphan at turn finish)
    /// answers by. Empty when the row is gone, and then no index is sent.
    pub(super) fn approval_options(&self, id: &str) -> Vec<String> {
        self.sh
            .store
            .get_approval(&ApprovalId(id.to_string()))
            .map(|a| ask_options(&a).to_vec())
            .unwrap_or_default()
    }

    /// `/rules`: the caller's own durable rules; the admin sees (and may
    /// remove) every subject's.
    pub fn rules_list(&self, who: &Principal) -> Result<Vec<ka_agent_core::rules::Rule>, Error> {
        let rules = if who.is_admin() {
            self.sh.store.all_rules()?
        } else {
            self.sh.store.rules_for_subject(&who.username)?
        };
        Ok(rules)
    }

    /// `/rules rm <id>`: a user removes only their own rules; the admin
    /// may remove any. Audited.
    pub async fn rule_remove(
        &self,
        id: &str,
        who: &Principal,
        source: &str,
    ) -> Result<bool, Error> {
        let removed = if who.is_admin() {
            self.sh.store.remove_rule_any(id)?
        } else {
            self.sh.store.remove_rule(&who.username, id)?
        };
        if removed {
            self.audit_for(
                who,
                audit_actions::RULE_RM,
                id,
                Some(format!("by {source}")),
            )?;
        }
        Ok(removed)
    }

    /// Decide the most recent pending approval of the caller's own session
    /// (console `/y` and `/n`). Returns Ok(false) when nothing is pending.
    pub async fn decide_latest(
        &self,
        decision: ApprovalDecision,
        source: &str,
    ) -> Result<bool, Error> {
        let who = self
            .principal_for_source(source)
            .ok_or_else(|| Error::Refused("unlinked sender".into()))?;
        let sid = match self.session_id_for(&who) {
            Some(sid) => sid,
            None => return Ok(false),
        };
        let latest = self
            .sh
            .store
            .pending_approvals(&sid)?
            .into_iter()
            .max_by_key(|a| a.created_ms);
        match latest {
            Some(a) => {
                self.decide(a.id.as_str(), decision, source).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    // ---- lifecycle ------------------------------------------------------

    /// Expiry sweep (timer-driven): pending approvals past their TTL are
    /// declined — the ask's own decline option — answered to the engine,
    /// and audited (fail closed). Every lapsed approval settles, with a
    /// live ask or without one: a card left pending by a crash expires
    /// like any other.
    pub async fn expire_approvals(&self) -> Result<Vec<ApprovalId>, Error> {
        let mut expired = self.sh.store.expire_pending(ka_agent_core::now_ms())?;
        // A sweep that stopped between marking a row and disarming its ask
        // (an audit error, a crash) leaves the ask in the pending set with
        // a row no longer pending: the next sweep would find no lapse for
        // it. Every ask whose row is already terminal is lapsed here.
        for (_, st) in self.users_by_activity() {
            let stale: Vec<ApprovalId> = {
                let g = st.lock();
                g.live
                    .as_ref()
                    .map(|l| {
                        l.pending_asks
                            .keys()
                            .filter(|id| {
                                self.sh
                                    .store
                                    .get_approval(id)
                                    .ok()
                                    .is_some_and(|row| row.status != ApprovalStatus::Pending)
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for id in stale {
                if !expired.contains(&id) {
                    expired.push(id);
                }
            }
        }
        // A delegate child's asks wait outside the `users` map, on the
        // child's own port (`runtime/delegate.rs`); its sweep declines any
        // armed ask whose row is no longer pending.
        let mut declined = self.expire_delegate_asks(&expired).await?;
        if expired.is_empty() {
            return Ok(expired);
        }
        // Each expired ask belongs to one user's live worker: answer there.
        for (_, st) in self.users_by_activity() {
            let answers: Vec<(String, Arc<PortSession>, String)> = {
                let g = st.lock();
                g.live
                    .as_ref()
                    .map(|l| {
                        expired
                            .iter()
                            .filter_map(|id| {
                                l.pending_asks.get(id).map(|ask| {
                                    (id.as_str().to_string(), Arc::clone(&l.port), ask.clone())
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if answers.is_empty() {
                continue;
            }
            // One lock for both fields. The state mutex is not reentrant:
            // a second `st.lock()` inside the same expression (the shape
            // this had) never returned, and took the maintenance loop and
            // the user's whole session down with it.
            let actor = {
                let g = st.lock();
                Principal::new(g.session.username.as_str(), g.role.as_str())
            };
            for (id, port, ask_id) in answers {
                let settled = ApprovalId(id.clone());
                // Off the pending set before the engine learns of the
                // decline, so the turn it may end finds no orphan to settle
                // a second time (as in `decide`'s Deny arm) — and before
                // the audit, so a failed row cannot leave it pending with a
                // terminal approval behind it.
                {
                    let mut g = st.lock();
                    if let Some(live) = g.live.as_mut() {
                        live.pending_asks.remove(&settled);
                    }
                }
                if let Err(e) =
                    self.audit_as("runtime", &actor, audit_actions::APPROVAL_EXPIRE, &id, None)
                {
                    eprintln!("runtime: approval expire audit {id}: {e}");
                }
                // Fail closed by shape: the decline is the ask's own last
                // option — index 2 only for the permission triple.
                let options = self.approval_options(&id);
                answer_ask(&port, ask_id, ApprovalDecision::Deny, &options)
                    .await
                    .ok();
                self.sh.emit(AgentEvent::ApprovalSettled {
                    id: id.clone(),
                    status: format!("{:?}", ApprovalStatus::Expired),
                });
                declined.push(settled);
            }
            // An expired ask while the session sat in `awaiting_approval` is
            // the end of that wait: with nothing else pending the turn must
            // settle.
            rt_maybe_idle(&self.sh, &st);
        }
        // Every other lapsed approval has no live ask to decline — its
        // worker died with a previous process, as after a crash or a
        // restart — so nothing is answered; the lapse is recorded and the
        // card settles all the same.
        for id in expired.iter().filter(|id| !declined.contains(id)) {
            self.record_lapsed(id);
        }
        Ok(expired)
    }

    /// Who a lapsed approval belonged to, for its audit row: the asking
    /// user as this process knows them, else the operator (a row from
    /// before users, or a user not seen yet by this process).
    pub(super) fn lapsed_owner(&self, row: &Approval) -> Principal {
        row.username
            .as_deref()
            .and_then(|username| self.user_handle(username))
            .map(|st| {
                let g = st.lock();
                Principal::new(g.session.username.as_str(), g.role.as_str())
            })
            .unwrap_or_else(Principal::operator)
    }

    /// The TTL settled `id` with no live ask to decline. Nothing is
    /// answered (the worker that posed the ask is gone), the lapse is the
    /// runtime's doing in the audit log, and the card settles like any
    /// other: the row is already terminal, so a failed audit row does not
    /// withhold the settle.
    fn record_lapsed(&self, id: &ApprovalId) {
        let owner = self
            .sh
            .store
            .get_approval(id)
            .map(|row| self.lapsed_owner(&row))
            .unwrap_or_else(|_| Principal::operator());
        let _ = self.audit_as(
            "runtime",
            &owner,
            audit_actions::APPROVAL_EXPIRE,
            id.as_str(),
            Some("no live ask to decline".into()),
        );
        self.sh.emit(AgentEvent::ApprovalSettled {
            id: id.as_str().to_string(),
            status: format!("{:?}", ApprovalStatus::Expired),
        });
    }

    /// Pending approval cards the caller can act on: their own session's
    /// cards, plus — for the admin — the escalated queue (D9), so channel
    /// `/approvals`/`/y` reach cards raised in another user's session.
    pub fn pending_approval_cards(
        &self,
        who: &Principal,
    ) -> Result<Vec<crate::surface::ApprovalCard>, Error> {
        let mut out: Vec<crate::surface::ApprovalCard> = match self.session_id_for(who) {
            Some(sid) => self
                .sh
                .store
                .pending_approvals(&sid)?
                .iter()
                .filter_map(crate::surface::ApprovalCard::from_approval)
                .collect(),
            None => Vec::new(),
        };
        if who.is_admin() {
            let known: Vec<String> = out.iter().map(|c| c.approval_id.clone()).collect();
            for card in self.escalated_cards(50)? {
                if !known.contains(&card.approval_id) {
                    out.push(card);
                }
            }
            for card in self.cards_for_user(&who.username)? {
                if !out.iter().any(|c| c.approval_id == card.approval_id) {
                    out.push(card);
                }
            }
        }
        Ok(out)
    }

    /// The admin queue: every card escalated by D9 (plus pre-users cards).
    pub fn escalated_cards(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::surface::ApprovalCard>, Error> {
        Ok(self
            .sh
            .store
            .escalated_approvals(limit)?
            .iter()
            .filter_map(crate::surface::ApprovalCard::from_approval)
            .collect())
    }

    /// The cards addressed to one user (their self-scope inbox).
    pub fn cards_for_user(
        &self,
        username: &str,
    ) -> Result<Vec<crate::surface::ApprovalCard>, Error> {
        Ok(self
            .sh
            .store
            .pending_approvals_for_user(username)?
            .iter()
            .filter_map(crate::surface::ApprovalCard::from_approval)
            .collect())
    }
}
