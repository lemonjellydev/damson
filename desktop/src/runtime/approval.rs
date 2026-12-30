//! The profile worker owns contact changes and durable activation. Network
//! jobs confirm identities and exchange readiness without holding up other
//! conversations. Only one outgoing request and one approval may be in flight.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Answer(RequestId),
    Join(Ticket),
}
struct Staged {
    prepared: Option<routing::record::Prepared>,
    id: ChatId,
    replacement: Option<profile::Friend>,
    initial: profile::Friend,
}
impl Staged {
    fn interrupted(&self) -> CodeProblem {
        if self.initial.bond.is_none() {
            CodeProblem::Pending
        } else {
            CodeProblem::Uncertain
        }
    }
}

struct Activation {
    id: ChatId,
    changed_route: bool,
    durable: bool,
}
struct Installing {
    origin: Origin,
    concurrent: Option<RequestId>,
    staged: Staged,
    proof: network::Proof<std::io::Result<Option<Session>>>,
}
#[derive(Default)]
pub(super) struct Commitments {
    create_after_answer: bool,
    approval: Option<(RequestId, network::Approval)>,
    installing: Vec<Installing>,
    // The other end can close a redundant stream before this side
    // learns the identity on the surviving connection.
    interrupted: Option<(RequestId, Vec<u8>, CodeProblem)>,
    // At most one join and one answer can refer to the same person.
    // Report the selected route's outcome to both callers.
    together: Option<(Origin, Origin)>,
    // The preferred route may finish before the other attempt reveals
    // its contact. Only that specific attempt can share the outcome.
    established: Option<(Origin, ChatId)>,
}
impl Commitments {
    fn handling(&self, answer: bool) -> bool {
        self.together.is_some()
            || (answer && self.interrupted.is_some())
            || self
                .installing
                .iter()
                .any(|op| matches!(op.origin, Origin::Answer(_)) == answer)
    }
    pub(super) fn active(&self) -> bool {
        self.approval.is_some() || !self.installing.is_empty() || self.interrupted.is_some()
    }

    pub(super) fn reserved(&self, id: ChatId, public: &[u8]) -> bool {
        self.approval
            .as_ref()
            .is_some_and(|(_, a)| a.public == public)
            || self
                .interrupted
                .as_ref()
                .is_some_and(|(_, key, _)| key == public)
            || self.holds(id)
    }

    #[cfg(test)]
    pub(super) fn answer_finished(&self) -> bool {
        self.approval
            .as_ref()
            .is_some_and(|(_, a)| a.result.finished())
    }

    #[cfg(test)]
    pub(super) fn start_finished(&self) -> bool {
        self.installing.iter().any(|op| op.proof.finished())
    }

    fn holds(&self, id: ChatId) -> bool {
        self.installing.iter().any(|op| op.staged.id == id)
    }
}

impl Worker<'_> {
    // On exit collect completed starts without querying history or
    // starting another handshake. Retire old queues after profile close.
    pub(super) fn stop_pairing(&mut self) -> Vec<ChatId> {
        self.joining = None;
        self.offer = None;
        if let Some(routes) = &mut self.routes {
            routes.creating = None;
        }
        let mut retired = Vec::new();
        for mut op in std::mem::take(&mut self.commits).installing {
            if let Some(Ok(Ok(session))) = op.proof.stop() {
                drop(session);
                if let Ok(Activation {
                    id,
                    changed_route: true,
                    durable: true,
                }) = self.activate_contact(op.staged)
                {
                    retired.push(id);
                }
            }
        }
        retired
    }

    pub(super) fn withdraw(&mut self, chat: ChatId) {
        if let Some(friend) = self.profile.friends().get(chat.0 as usize) {
            // The outgoing request may not have learned this key yet.
            let public = friend.public.clone();
            if let Some((_, dial)) = &mut self.joining {
                dial.exclude(chat);
            }
            self.stop_contacts(|_, key| key == public);
        }
    }

    pub(super) fn offline_pairing(&mut self) {
        self.finish_starts();
        if let Some((request, _)) = &self.commits.approval {
            let answer = Origin::Answer(*request);
            if let Some(id) = self.activation_for(answer) {
                self.commits.approval = None;
                self.report_pair(answer, Ok(id));
            }
        }
        self.stop_contacts(|_, _| true);
        self.revoke();
        if let Some((ticket, mut dial)) = self.joining.take() {
            let stopped = if dial.uncertain() {
                CodeProblem::Uncertain
            } else {
                CodeProblem::Stopped
            };
            dial.cancel();
            drop(dial);
            self.out.emit(Tell::Joined {
                ticket,
                result: Err(stopped),
            });
        }
    }
    pub(super) fn join(&mut self, ticket: Ticket, code: String) {
        self.join_attempt(ticket, code, true);
    }

    pub(super) fn join_attempt(&mut self, ticket: Ticket, code: String, refresh: bool) {
        let dial = if !self.online
            || self.joining.is_some()
            || self.commits.handling(false)
            || self.registry.as_ref().is_some_and(|r| r.join.is_some())
        {
            Err(CodeProblem::NotConnected)
        } else if code.len() > pairing::MAX_CODE_BYTES {
            Err(CodeProblem::NotValid)
        } else {
            if refresh
                && let Some(state) = self.registry.as_mut()
                && state.checking()
            {
                state.join = Some((ticket, code));
                return;
            }
            let text = code.replace(' ', "");
            match &self.routes {
                None if self.registry.is_some() => Err(CodeProblem::NotConnected),
                Some(r) => match Dial::routed(&text, &self.profile.identity, &r.links) {
                    Ok(dial) => Ok(dial),
                    Err(network::RouteError::UnknownOperator)
                        if refresh && self.registry.is_some() =>
                    {
                        // Only the list host can supply a new address. Never
                        // repeat an attempt after contacting a relay.
                        self.refresh_relays(true);
                        if let Some(state) = self.registry.as_mut()
                            && state.checking()
                        {
                            state.join = Some((ticket, code));
                            return;
                        }
                        Err(CodeProblem::NotValid)
                    }
                    Err(_) => Err(CodeProblem::NotValid),
                },
                None => Dial::new(&text, &self.profile.identity),
            }
        };
        match dial {
            Ok(dial) => {
                if matches!(self.commits.established, Some((Origin::Join(_), _))) {
                    self.commits.established = None;
                }
                self.joining = Some((ticket, dial));
            }
            Err(why) => self.out.emit(Tell::Joined {
                ticket,
                result: Err(why),
            }),
        }
    }
    pub(super) fn cancel_join(&mut self, ticket: Ticket) {
        if let Some(state) = self.registry.as_mut()
            && state
                .join
                .as_ref()
                .is_some_and(|(current, _)| ticket == *current)
        {
            state.join = None;
            self.out.emit(Tell::Joined {
                ticket,
                result: Err(CodeProblem::Stopped),
            });
            return;
        }
        let join = Origin::Join(ticket);
        // The approval may still be waiting for the peer's reply.
        // The authenticated join already proved the same identity.
        if let Some((request, _)) = &self.commits.approval
            && self
                .commits
                .installing
                .iter()
                .any(|op| op.origin == join && op.concurrent == Some(*request))
        {
            self.commits.together = Some((join, Origin::Answer(*request)));
            self.commits.approval = None;
        }
        if let Some((selected, other)) = self.commits.together
            && (selected == join || other == join)
        {
            // The explicit acceptance remains valid if the user
            // cancels the redundant join for the same identity.
            if selected == join
                && let Some(start) = self
                    .commits
                    .installing
                    .iter_mut()
                    .find(|op| op.origin == join)
            {
                start.origin = other;
            }
            self.commits.together = None;
            self.out.emit(Tell::Joined {
                ticket,
                result: Err(CodeProblem::Stopped),
            });
        }
        self.stop_contacts(|origin, _| origin == Origin::Join(ticket));
        if let Some((current, dial)) = &mut self.joining
            && ticket == *current
        {
            dial.cancel();
        }
    }
    pub(super) fn answer(&mut self, request: RequestId, accept: bool) {
        let had = self.offer.is_some();
        let result = Offer::begin(
            &mut self.offer,
            request,
            accept,
            self.profile.friends(),
            |id| self.commits.holds(id) || self.talks[id.0 as usize].session.is_some(),
        );
        match result {
            Ok(op) => {
                if matches!(self.commits.established, Some((Origin::Answer(_), _))) {
                    self.commits.established = None;
                }
                if let Some(i) = self
                    .profile
                    .friends()
                    .iter()
                    .position(|f| f.public == op.public)
                {
                    // A suspended reconnect can leave the peer waiting for a
                    // response on a stream this worker no longer polls.
                    self.talks[i].stop_reconnect();
                }
                self.commits.approval = Some((request, op));
                self.incomplete(None);
            }
            Err(how) => self.out.emit(Tell::Answered { request, how }),
        }
        if let Some(offer) = &self.offer {
            self.out.emit(Tell::Requests(offer.requests()));
        } else if had {
            self.out.emit(Tell::Requests(Vec::new()));
            self.out.emit(Tell::Invitation(None));
        }
    }
    pub(super) fn invite(&mut self) {
        if self.commits.approval.is_some() || self.commits.handling(true) {
            self.commits.create_after_answer = true;
            return;
        }
        if self.routes.as_ref().is_some_and(|r| r.creating.is_some()) {
            return;
        }
        self.revoke();
        if !self.online {
            self.out.emit(Tell::NoInvitation(Problem::NotConnected));
        } else if let Some(state) = self.registry.as_mut()
            && state.checking()
        {
            state.create = true;
        } else if let Some(routes) = &mut self.routes {
            routes.creating = Some(Offer::prepare(&routes.links));
        } else if self.registry.is_some() {
            self.out.emit(Tell::NoInvitation(Problem::NotConnected));
        } else {
            self.show_offer(Offer::new(&self.profile.identity));
        }
    }

    fn show_offer(&mut self, created: std::io::Result<Offer>) {
        if let Ok(mut offer) = created
            && let Ok(code) = offer.code()
        {
            self.offer = Some(offer);
            self.out.emit(Tell::Invitation(Some(Invitation {
                code,
                expires: network::now() + pairing::LIFETIME.as_secs() as i64,
            })));
        } else {
            self.out.emit(Tell::NoInvitation(Problem::NotConnected));
        }
    }
    pub(super) fn revoke(&mut self) {
        if self.end_invitation() {
            self.out.emit(Tell::InvitationCanceled);
        }
    }

    /// The result of creation can already be on its way to the window, so
    /// confirm the cancellation in every case. The window waits for it.
    pub(super) fn stop_inviting(&mut self) {
        self.end_invitation();
        self.out.emit(Tell::InvitationCanceled);
    }

    /// Withdraw the current code and end any creation in progress. Returns
    /// whether a creation had not finished yet.
    fn end_invitation(&mut self) -> bool {
        if self.offer.take().is_some() {
            self.out.emit(Tell::Requests(Vec::new()));
            self.out.emit(Tell::Invitation(None));
        }
        let creating = self
            .routes
            .as_mut()
            .and_then(|r| r.creating.take())
            .is_some();
        let waiting = self
            .registry
            .as_mut()
            .is_some_and(|s| std::mem::take(&mut s.create));
        std::mem::take(&mut self.commits.create_after_answer) || creating || waiting
    }

    pub(super) fn poll_pairing(&mut self) {
        if let Some(routes) = &mut self.routes
            && let Some(result) = routes.creating.as_mut().and_then(network::Job::poll)
        {
            routes.creating = None;
            if matches!(result, Err("registration")) {
                self.registration_failed();
            }
            let offer = result
                .map_err(std::io::Error::other)
                .and_then(|ready| Offer::routed(&self.profile.identity, ready));
            self.show_offer(offer);
        }
        self.progress_contacts();
        if self.commits.create_after_answer
            && self.commits.approval.is_none()
            && !self.commits.handling(true)
        {
            self.commits.create_after_answer = false;
            self.invite();
        }
        if let Some(offer) = &mut self.offer {
            if !offer.live() {
                self.revoke();
            } else if offer.poll(&mut self.request_id, self.profile.friends()) {
                self.out.emit(Tell::Requests(offer.requests()));
            }
        }
        if let Some((ticket, dial)) = &mut self.joining {
            let ticket = *ticket;
            let asked = dial.asked();
            if let Some(result) = dial.poll() {
                let result = result.and_then(|contact| {
                    if dial.excluded(self.profile.friends(), contact.public_key()) {
                        Err(CodeProblem::Stopped)
                    } else {
                        Ok(contact)
                    }
                });
                self.joining = None;
                if let Some((request, key, why)) = self.commits.interrupted.take() {
                    let answer = Origin::Answer(request);
                    if result.as_ref().is_ok_and(|c| c.public_key() == key) {
                        self.commits.together = Some((Origin::Join(ticket), answer));
                    } else {
                        self.report_pair(answer, Err(why));
                    }
                }
                match result {
                    Ok(contact) => self.start_contact(Origin::Join(ticket), contact),
                    Err(why) => self.out.emit(Tell::Joined {
                        ticket,
                        result: Err(why),
                    }),
                }
            } else if !asked && dial.asked() {
                self.out.emit(Tell::Asked { ticket });
            }
        }
    }

    fn report_pair(&mut self, origin: Origin, result: Result<ChatId, CodeProblem>) {
        self.refresh_requests();
        self.incomplete(None);
        self.report_origin(origin, result);
        if let Some((primary, other)) = self.commits.together
            && primary == origin
        {
            self.commits.together = None;
            self.report_origin(other, result);
        }
    }

    fn report_origin(&self, origin: Origin, result: Result<ChatId, CodeProblem>) {
        match origin {
            Origin::Join(ticket) => self.out.emit(Tell::Joined { ticket, result }),
            Origin::Answer(request) => {
                let how = match result {
                    Ok(id) => Answered::Accepted(id),
                    Err(CodeProblem::AlreadyConnected) => Answered::AlreadyConnected,
                    Err(CodeProblem::Pending) => Answered::Pending,
                    Err(_) => Answered::Uncertain,
                };
                self.out.emit(Tell::Answered { request, how });
            }
        }
    }

    // Crossed invitations must settle on the same connection at both ends.
    // The lower public key's invitation wins regardless of arrival order.
    fn share_contact(&mut self, origin: Origin, public: &[u8]) -> bool {
        let preferred =
            matches!(origin, Origin::Answer(_)) == (self.profile.identity.public_key() < public);
        if let Some((waiting, id)) = self.commits.established
            && waiting == origin
        {
            self.commits.established = None;
            let f = self.profile.friend(id);
            if !preferred && f.public == public && f.bond == Some(Bond::Friend) {
                self.report_pair(origin, Ok(id));
                return true;
            }
        }
        if let Some((id, approval)) = &self.commits.approval
            && approval.public == public
            && !preferred
        {
            self.commits.together = Some((Origin::Answer(*id), origin));
            return true;
        }
        if let Some(i) = self
            .commits
            .installing
            .iter()
            .position(|op| op.staged.initial.public == public)
        {
            let other = self.commits.installing[i].origin;
            if preferred {
                drop(self.commits.installing.swap_remove(i));
                self.commits.together = Some((origin, other));
            } else {
                self.commits.together = Some((other, origin));
                return true;
            }
        }
        false
    }

    fn start_contact(&mut self, origin: Origin, contact: Contact) {
        if self.share_contact(origin, contact.public_key()) {
            return;
        }
        match self.prepare_contact(&contact) {
            Err(why) => self.report_pair(origin, Err(why)),
            Ok(staged) => {
                let peer = staged.initial.peer;
                let end = network::introduction_deadline();
                let direct = self.routes.as_ref().map(|r| r.direct.clone());
                let proof = contact.interrupter().and_then(|stop| {
                    let Some(policy) = direct else {
                        return network::Proof::spawn(stop, move || {
                            contact.start_chat(peer, end).map(Some)
                        });
                    };
                    let attempt = routing::record::Lease::default();
                    if !attempt.attach(stop) {
                        return Err(std::io::ErrorKind::ConnectionAborted.into());
                    }
                    let cancel = attempt.clone();
                    network::Proof::spawn(Box::new(move || cancel.retire()), move || {
                        // start_routed runs this callback only after both
                        // profiles have confirmed the saved contact.
                        contact.start_routed(peer, end, |control| {
                            policy.prepare(peer, true, &attempt, control)
                        })
                    })
                });
                match proof {
                    Ok(proof) => {
                        let concurrent = self.commits.approval.as_ref().and_then(|(id, op)| {
                            (op.public == staged.initial.public).then_some(*id)
                        });
                        self.commits.installing.push(Installing {
                            origin,
                            concurrent,
                            staged,
                            proof,
                        });
                    }
                    Err(_) => self.report_pair(origin, Err(staged.interrupted())),
                }
            }
        }
    }

    fn activation_for(&mut self, origin: Origin) -> Option<ChatId> {
        let (waiting, id) = self.commits.established?;
        if waiting != origin || self.profile.friend(id).bond != Some(Bond::Friend) {
            return None;
        }
        self.commits.established = None;
        Some(id)
    }

    // Only wait on a decision already in progress. A request still
    // awaiting user consent can outlive the confirmation deadline.
    fn wait_for_identity(&mut self, request: RequestId, key: Vec<u8>, why: CodeProblem) -> bool {
        if self.commits.together.is_none()
            && self.joining.as_mut().is_some_and(|(_, d)| d.deciding())
        {
            self.commits.interrupted = Some((request, key, why));
            return true;
        }
        false
    }

    fn progress_contacts(&mut self) {
        self.finish_starts();
        if let Some((_, approval)) = &mut self.commits.approval
            && let Some(result) = approval.result.poll()
            && let Some((request, approval)) = self.commits.approval.take()
        {
            match result.unwrap_or(Err(Answered::Uncertain)) {
                Ok(contact) => self.start_contact(Origin::Answer(request), contact),
                Err(how) => {
                    // A second transport can fail after the selected one
                    // proved the same authenticated contact. Only that
                    // attempt's activation can confirm the friendship.
                    let answer = Origin::Answer(request);
                    if let Some(id) = self.activation_for(answer) {
                        self.report_pair(answer, Ok(id));
                        return;
                    }
                    if let Some(op) = self
                        .commits
                        .installing
                        .iter()
                        .find(|op| op.concurrent == Some(request))
                    {
                        self.commits.together = Some((op.origin, answer));
                        return;
                    }
                    if how == Answered::Uncertain
                        && self.wait_for_identity(request, approval.public, CodeProblem::Uncertain)
                    {
                        return;
                    }
                    self.incomplete(None);
                    self.out.emit(Tell::Answered { request, how });
                    if let Some((_, other)) = self.commits.together.take() {
                        self.report_origin(other, Err(CodeProblem::Uncertain));
                    }
                }
            }
        }
    }

    // Going offline can collect completed starts without polling new approvals.
    fn finish_starts(&mut self) {
        for i in (0..self.commits.installing.len()).rev() {
            let proof = &mut self.commits.installing[i].proof;
            let result = if self.online {
                proof.poll()
            } else {
                proof.stop()
            };
            if let Some(result) = result {
                let Installing {
                    origin,
                    staged,
                    concurrent,
                    ..
                } = self.commits.installing.swap_remove(i);
                let outcome = match result {
                    Ok(Ok(session)) => self.complete_contact(staged, session),
                    _ => {
                        let interrupted = staged.interrupted();
                        if let Origin::Answer(request) = origin
                            && self.wait_for_identity(request, staged.initial.public, interrupted)
                        {
                            continue;
                        }
                        Err(interrupted)
                    }
                };
                if let Ok(id) = outcome {
                    // A code can wait for approval long after a different
                    // route becomes active. Only overlap confirmed exchanges.
                    let other = match origin {
                        Origin::Answer(_) => self.joining.as_mut().and_then(|(ticket, dial)| {
                            dial.deciding().then_some(Origin::Join(*ticket))
                        }),
                        Origin::Join(_) => self
                            .commits
                            .approval
                            .as_ref()
                            .filter(|(request, _)| Some(*request) == concurrent)
                            .map(|(request, _)| Origin::Answer(*request)),
                    };
                    if let Some(waiting) = other {
                        self.commits.established = Some((waiting, id));
                    }
                }
                self.report_pair(origin, outcome);
            }
        }
    }

    fn stop_contacts(&mut self, matching: impl Fn(Origin, &[u8]) -> bool) {
        if let Some((request, key, why)) = &self.commits.interrupted
            && matching(Origin::Answer(*request), key)
        {
            let origin = Origin::Answer(*request);
            let why = *why;
            self.commits.interrupted = None;
            self.report_pair(origin, Err(why));
        }
        if let Some((request, approval)) = &self.commits.approval
            && matching(Origin::Answer(*request), &approval.public)
        {
            let request = *request;
            self.commits.approval = None;
            self.report_pair(Origin::Answer(request), Err(CodeProblem::Uncertain));
        }
        for i in (0..self.commits.installing.len()).rev() {
            let op = &self.commits.installing[i];
            if matching(op.origin, &op.staged.initial.public) {
                let origin = op.origin;
                let why = op.staged.interrupted();
                drop(self.commits.installing.swap_remove(i));
                self.report_pair(origin, Err(why));
            }
        }
    }

    pub(super) fn finish_retry(&mut self, id: ChatId, initial: profile::Friend) {
        if initial.bond.is_none() {
            let _ = self.activate_contact(Staged {
                id,
                initial,
                replacement: None,
                prepared: None,
            });
        }
    }

    pub(super) fn install_retry(
        &mut self,
        id: ChatId,
        initial: profile::Friend,
        session: Session,
    ) -> bool {
        self.complete_contact(
            Staged {
                id,
                initial,
                replacement: None,
                prepared: None,
            },
            Some(session),
        )
        .is_ok()
    }

    #[cfg(test)]
    pub(super) fn connect(&mut self, contact: Contact) -> Result<ChatId, CodeProblem> {
        let staged = self.prepare_contact(&contact)?;
        let session = contact
            .start_chat(staged.initial.peer, deadline())
            .map_err(|_| staged.interrupted())?;
        self.complete_contact(staged, Some(session))
    }

    fn prepare_contact(&mut self, contact: &Contact) -> Result<Staged, CodeProblem> {
        // Refuse a concurrent attempt for this identity while its previous
        // contact is waiting for the peer to confirm storage.
        if self
            .commits
            .installing
            .iter()
            .any(|op| op.staged.initial.public == contact.public_key())
        {
            return Err(CodeProblem::Uncertain);
        }
        if network::blocked(self.profile.friends(), contact.public_key()) {
            return Err(CodeProblem::Blocked);
        }
        let friends = self.profile.friends();
        if let Some((_, approval)) = &self.commits.approval
            && approval.public != contact.public_key()
            && profile::contacts(friends) + 1 >= profile::MAX_FRIENDS
            && !friends.iter().any(|f| f.public == approval.public)
            && !friends.iter().any(|f| f.public == contact.public_key())
        {
            return Err(CodeProblem::ContactLimit);
        }
        if !profile::has_room_for(self.profile.friends(), contact.public_key()) {
            return Err(CodeProblem::ContactLimit);
        }
        // The requester learns the inviter's key only after approval.
        if let Some(i) = self
            .profile
            .friends()
            .iter()
            .position(|f| f.public == contact.public_key())
        {
            // Drain buffered events even during a text pause. A receipt and
            // close may already be waiting. Keep the existing connection if
            // the result is inconclusive or the time budget runs out.
            let until = Instant::now() + REPAIR_BUDGET;
            while self.talks[i].session.is_some() {
                if Instant::now() >= until || !self.receive(i) {
                    return Err(CodeProblem::AlreadyConnected);
                }
            }
        }
        // Builds without relays need the record too. An update can add relays,
        // and a record missing by then can only be replaced by another pairing.
        let mut prepared = Some(
            routing::record::Prepared::begin(&self.profile, contact, network::now() as u64)
                .map_err(|_| CodeProblem::Uncertain)?,
        );
        let previous = self
            .profile
            .friends()
            .iter()
            .find(|f| f.bond.is_none() && f.public == contact.public_key())
            .cloned();
        let before = profile::contacts(self.profile.friends());
        let staged = self.profile.stage(contact);
        // A new pending entry can be installed before a sync failure.
        if before < profile::contacts(self.profile.friends()) {
            self.report_contact_limit();
        }
        self.talks
            .resize_with(self.profile.friends().len(), Talk::new);
        // A failed sync can still leave the new profile on disk. Keep its
        // directory checkpoint whenever that exact route is installed.
        let (_, _, route) = contact.contact_secrets();
        if let Some(i) = self.profile.friends().iter().position(|f| {
            f.bond.is_none() && f.public == contact.public_key() && *f.route == *route
        }) && let Some(p) = prepared.take()
        {
            p.keep();
            if staged.is_ok()
                && let Some(old) = previous
                && *old.route != *route
            {
                // Retire the job's lease first. A concurrent checkpoint
                // write could otherwise leave files behind.
                self.talks[i].routed = None;
                self.retire_route(&old);
            }
        }
        let Ok((id, replacement)) = staged else {
            self.chats();
            // Directory sync may fail after the file was replaced.
            // A previous attempt for this key cannot authorize a retry.
            let (_, _, route) = contact.contact_secrets();
            if let Some(i) = self.profile.friends().iter().position(|f| {
                f.bond.is_none() && f.public == contact.public_key() && *f.route == *route
            }) {
                self.talks[i] = Talk::new();
                return Err(CodeProblem::Pending);
            }
            return Err(CodeProblem::Uncertain);
        };
        if replacement.is_some() {
            self.disconnect(id.0 as usize);
            self.chats();
        } else {
            self.talks[id.0 as usize] = Talk::new();
        }
        let initial = self.profile.friend(id).clone();
        Ok(Staged {
            prepared,
            id,
            replacement,
            initial,
        })
    }

    pub(super) fn retire_route(&self, old: &profile::Friend) {
        if routing::record::retire(&self.profile, old).is_err() {
            eprintln!("Damson could not remove a retired routing record.");
        }
    }

    fn activate_contact(&mut self, staged: Staged) -> Result<Activation, CodeProblem> {
        let Staged {
            prepared,
            id,
            replacement,
            initial,
        } = staged;
        if !self.profile.friends().get(id.0 as usize).is_some_and(|f| {
            f.peer == initial.peer
                && f.public == initial.public
                && f.route == initial.route
                && f.bond == initial.bond
        }) {
            return Err(CodeProblem::Uncertain);
        }
        let prior = replacement
            .as_ref()
            .map(|_| self.profile.friend(id).route.clone());
        let durable = self.profile.activate(id, replacement).is_ok();
        let changed_route = prior.is_some_and(|route| route != self.profile.friend(id).route);
        if changed_route && let Some(p) = prepared {
            p.keep();
            self.talks[id.0 as usize].route = Route::Ready;
            if durable && initial.bond == Some(Bond::Friend) {
                self.retire_route(&initial);
            }
        }
        Ok(Activation {
            id,
            changed_route,
            durable,
        })
    }

    fn complete_contact(
        &mut self,
        staged: Staged,
        mut session: Option<Session>,
    ) -> Result<ChatId, CodeProblem> {
        let Activation {
            id,
            changed_route,
            durable,
        } = self.activate_contact(staged).inspect_err(|_| {
            if let Some(session) = &mut session {
                session.interrupt();
            }
        })?;
        if changed_route {
            self.retire_queue(id, durable);
        }
        self.reload_queue(id.0 as usize);
        self.refresh_requests();
        if !durable {
            self.chats();
            return Err(if self.profile.friend(id).bond.is_none() {
                CodeProblem::Pending
            } else {
                CodeProblem::Uncertain
            });
        }
        let talk = &mut self.talks[id.0 as usize];
        if let Some(session) = &mut session {
            session.swap_ring_history(&mut talk.rings);
        }
        talk.session = session;
        talk.stop_reconnect();
        talk.reconnecting = false;
        self.chats();
        Ok(id)
    }
}
