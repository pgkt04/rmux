// Ported from tmux tty.c, tty-keys.c, server-client.c @ 8f25579c
use super::{
    broker::{self, Renderer},
    client::{
        Capability, ClientTspState, PROBE_DEADLINE, PROBE_RETRY_DELAYS, ProbeRetry, RequestOwner,
        Slot,
    },
    surface::SurfaceId,
    wire::{Hello, WireMessage},
};
use crate::{
    client::ClientFlags,
    ids::{ClientId, PaneId, TimerId},
    model::Server,
};
use rmux_tty::{
    keys::{Da1Owner, Recognition},
    tty::{ProtocolTransaction, TtyFlags},
};
use serde_json::{Value, json};
use std::{collections::VecDeque, time::Duration};

pub(super) fn cancel_timer(server: &mut Server, timer: TimerId) {
    if let Some(crate::server::event_loop::LoopAction::Deferred(id)) =
        server.event_loop.timer_action(timer)
    {
        server.deferred.remove(id);
    }
    server.event_loop.cancel(timer);
}

fn cancel_probe_timer(server: &mut Server, client: ClientId) {
    let timer = server
        .clients
        .get_mut(client)
        .and_then(|c| c.tsp.timer.take());
    if let Some(timer) = timer {
        cancel_timer(server, timer);
    }
}

/// Detect the client's TSP support afresh, with the full retry budget.
pub fn probe_client(server: &mut Server, client: ClientId) {
    send_probe(server, client, false);
}

/// The client sent input or resized: one more probe if the newest one went
/// unanswered and the client still shows the grid for want of an answer.
pub fn client_activity(server: &mut Server, client: ClientId) {
    let Some(c) = server.clients.get_mut(client) else {
        return;
    };
    if !c.tsp.probe.unanswered
        || c.tsp.probe.on_activity
        || c.tsp.capability != Capability::Unsupported
    {
        return;
    }
    c.tsp.probe.on_activity = true;
    send_probe(server, client, true);
}

/// Send a detection probe. A `retry` keeps the grid the client fell back to
/// (no `Probing`, so no `pending` view) and its retry count; only the
/// client's answer changes its capability.
fn send_probe(server: &mut Server, client: ClientId, retry: bool) {
    if !server.tsp_broker_enabled {
        return;
    }
    let Some(c) = server.clients.get(client) else {
        return;
    };
    if c.flags.contains(ClientFlags::NO_TSP) {
        refuse_tsp(server, client);
        return;
    }
    if c.tsp.projection.is_some()
        || c.flags.contains(ClientFlags::CONTROL)
        || !c
            .tty
            .as_ref()
            .is_some_and(|tty| tty.flags().contains(TtyFlags::STARTED))
    {
        return;
    }
    cancel_probe_timer(server, client);
    let c = server.clients.get_mut(client).expect("client checked");
    let tty = c.tty.as_mut().expect("tty checked");
    let generation = tty.protocol_generation();
    if c.tsp.generation != generation {
        c.tsp.invalidate(generation);
    }
    for request in &mut c.tsp.requests {
        if matches!(request.owner, RequestOwner::Detection) {
            request.completed = true;
            request.hello = None;
        }
    }
    c.tsp.rebuild_attempted = false;
    c.tsp.failed_logical = None;
    c.tsp.host_reopen_unacked = false;
    c.tsp.diagnostic = None;
    c.tsp.visible = true;
    c.tsp.projection_hello = None;
    if retry {
        c.tsp.probe.unanswered = false;
    } else {
        c.tsp.probe = ProbeRetry::default();
    }
    let token = c.tsp.request(RequestOwner::Detection);
    if retry {
        c.tsp.capability = Capability::Unsupported;
    }
    let query = WireMessage::json(b'q', &json!({"q":"hello","v":[1],"app":"rmux"}));
    if tty
        .queue_da1(
            Da1Owner::Token(token),
            ProtocolTransaction::new(query.encode()).control(),
        )
        .is_err()
    {
        c.tsp.requests.pop_back();
        c.tsp.capability = Capability::Unsupported;
        c.tsp.diagnostic = Some("TSP probe output queue full".into());
        broker::recompute(server);
        return;
    }
    let (timer, _) = crate::server::event_loop::schedule_deferred(
        server,
        PROBE_DEADLINE,
        Box::new(move |server| {
            let Some(c) = server.clients.get_mut(client) else {
                return;
            };
            if !probe_generation_live(c, generation) {
                return;
            }
            if !c
                .tsp
                .requests
                .iter()
                .any(|r| r.token == token && r.generation == generation && !r.completed)
            {
                return;
            }
            c.tsp.timer = None;
            c.tsp.expire(token);
            let delay = PROBE_RETRY_DELAYS.get(c.tsp.probe.timed).copied();
            broker::recompute(server);
            if let Some(delay) = delay {
                schedule_probe_retry(server, client, generation, delay);
            }
        }),
    );
    if let Some(c) = server.clients.get_mut(client) {
        c.tsp.timer = Some(timer);
    }
}

fn refuse_tsp(server: &mut Server, client: ClientId) {
    cancel_probe_timer(server, client);
    let Some(c) = server.clients.get_mut(client) else {
        return;
    };
    for request in &mut c.tsp.requests {
        if matches!(request.owner, RequestOwner::Detection) {
            request.completed = true;
            request.hello = None;
        }
    }
    c.tsp.probe = ProbeRetry::default();
    c.tsp.capability = Capability::Unsupported;
    broker::recompute(server);
}

/// The client's TSP state and tty are still those of protocol `generation`.
fn probe_generation_live(c: &crate::client::Client, generation: u64) -> bool {
    c.tsp.generation == generation
        && c.tty
            .as_ref()
            .is_some_and(|tty| tty.protocol_generation() == generation)
}

/// After `delay`, probe again unless an answer settled the capability or the
/// one-shot retry on input did so first. Each retry takes the next
/// `PROBE_RETRY_DELAYS` entry when it too goes unanswered.
fn schedule_probe_retry(server: &mut Server, client: ClientId, generation: u64, delay: Duration) {
    let (timer, _) = crate::server::event_loop::schedule_deferred(
        server,
        delay,
        Box::new(move |server| {
            let Some(c) = server.clients.get_mut(client) else {
                return;
            };
            if !probe_generation_live(c, generation)
                || !c.tsp.probe.unanswered
                || c.tsp.capability != Capability::Unsupported
            {
                return;
            }
            c.tsp.timer = None;
            c.tsp.probe.timed += 1;
            send_probe(server, client, true);
        }),
    );
    if let Some(c) = server.clients.get_mut(client) {
        c.tsp.timer = Some(timer);
    }
}

/// After 1 s without the host's answer to the `q blobs` of request `token`,
/// the projection waiting on it sends its replay with every blob.
pub(super) fn time_blob_wait(server: &mut Server, client: ClientId, token: u64) -> TimerId {
    let generation = server.clients.get(client).map_or(0, |c| c.tsp.generation);
    crate::server::event_loop::schedule_deferred(
        server,
        Duration::from_secs(1),
        Box::new(move |server| {
            let Some(c) = server.clients.get_mut(client) else {
                return;
            };
            if c.tsp.generation != generation
                || c.tty
                    .as_ref()
                    .is_none_or(|tty| tty.protocol_generation() != generation)
            {
                return;
            }
            let ClientTspState {
                requests,
                confirmed_blobs,
                ..
            } = &mut c.tsp;
            let Some(request) = requests
                .iter()
                .find(|r| r.token == token && r.generation == generation && !r.completed)
            else {
                return;
            };
            let RequestOwner::Replay { pane, projection } = request.owner else {
                return;
            };
            for id in &request.blobs {
                confirmed_blobs.remove(id);
            }
            c.tsp.expire(token);
            resume_after_blob_wait(server, client, pane, projection);
        }),
    )
    .0
}

/// The projection `projection` of `pane` waits no longer for the host's
/// blobs and sends its replay. The timeout of the wait, if it was waiting.
fn resume_after_blob_wait(
    server: &mut Server,
    client: ClientId,
    pane: PaneId,
    projection: u64,
) -> Option<TimerId> {
    let timeout = server
        .clients
        .get_mut(client)?
        .tsp
        .projections_mut()
        .find(|p| p.pane == pane && p.generation == projection)?
        .end_blob_wait()?;
    broker::project_pending(server, client);
    Some(timeout)
}

pub fn client_sync(server: &mut Server, client: ClientId) {
    let Some(c) = server.clients.get(client) else {
        return;
    };
    let generation = c
        .tty
        .as_ref()
        .map_or(c.tsp.generation, |tty| tty.protocol_generation());
    let started = !c.flags.intersects(
        ClientFlags::DEAD | ClientFlags::EXIT | ClientFlags::EXITED | ClientFlags::SUSPENDED,
    ) && c
        .tty
        .as_ref()
        .is_some_and(|tty| tty.flags().contains(TtyFlags::STARTED));
    let changed = generation != c.tsp.generation;
    if changed || !started {
        cancel_probe_timer(server, client);
        broker::close_projection(server, client);
        if let Some(c) = server.clients.get_mut(client) {
            c.tsp.invalidate(generation);
        }
        broker::recompute(server);
    }
    let physical = server.clients.get(client).is_some_and(|c| {
        c.tty.is_some()
            && !c.flags.intersects(
                ClientFlags::DEAD
                    | ClientFlags::EXIT
                    | ClientFlags::EXITED
                    | ClientFlags::SUSPENDED,
            )
    });
    if started
        && physical
        && server
            .clients
            .get(client)
            .is_some_and(|c| c.tsp.capability == Capability::Unknown)
    {
        probe_client(server, client);
    }
    if started && physical {
        broker::project_pending(server, client);
    }
}

pub fn client_sentinel(server: &mut Server, client: ClientId, raw: &[u8]) {
    let owner = server
        .clients
        .get_mut(client)
        .and_then(|c| c.tty.as_mut())
        .and_then(|tty| tty.resolve_da1());
    match owner {
        Some(Da1Owner::Discovery) => {
            if let Recognition::Complete(_, discovery) = rmux_tty::keys::parse_primary_da(raw) {
                crate::client::tty_io::apply_discovery(server, client, discovery);
            }
        }
        Some(Da1Owner::Token(token)) => {
            let detection = server.clients.get(client).is_some_and(|c| {
                c.tsp.requests.front().is_some_and(|r| {
                    r.token == token && r.owner == RequestOwner::Detection && !r.completed
                })
            });
            let resolved = server
                .clients
                .get_mut(client)
                .and_then(|c| c.tsp.sentinel(token));
            if detection {
                cancel_probe_timer(server, client);
            }
            if resolved.is_some() {
                broker::recompute(server);
            }
            if let Some(RequestOwner::Replay { pane, projection }) = resolved
                && let Some(timeout) = resume_after_blob_wait(server, client, pane, projection)
            {
                cancel_timer(server, timeout);
            }
        }
        Some(Da1Owner::Stop) | None => {}
    }
}

pub(super) fn outer_surface(outer: &str) -> Option<SurfaceId> {
    outer.rsplit_once(":s")?.1.parse().ok().map(SurfaceId)
}

fn client_live(c: &crate::client::Client) -> bool {
    c.tty.as_ref().is_some_and(|tty| {
        tty.flags().contains(TtyFlags::STARTED) && tty.protocol_generation() == c.tsp.generation
    }) && c.flags.contains(ClientFlags::ATTACHED)
        && !c.flags.intersects(
            ClientFlags::CONTROL
                | ClientFlags::DEAD
                | ClientFlags::EXIT
                | ClientFlags::EXITED
                | ClientFlags::SUSPENDED,
        )
}

fn mapped_surface(server: &Server, client: ClientId, sf: &str) -> Option<(PaneId, SurfaceId)> {
    let c = server.clients.get(client)?;
    if !client_live(c) {
        return None;
    }
    let projection = c.tsp.projection.as_ref()?;
    if !projection.is_open() || projection.outer != sf {
        return None;
    }
    let session = server.sessions.get(c.session?)?;
    let window = server.winlinks.get(session.current?)?.window;
    if server.windows.get(window)?.active != Some(projection.pane) {
        return None;
    }
    let pane = server.panes.get(projection.pane)?;
    if pane.window != window {
        return None;
    }
    let state = pane.tsp.as_ref()?;
    if !state.registered || state.renderer != Renderer::Native || state.switch.is_some() {
        return None;
    }
    let id = outer_surface(&projection.outer)?;
    let surface = state.surfaces.get(id)?;
    if state.surfaces.selected_id() != Some(id)
        || !surface.listens()
        || surface.wire_id != projection.logical
    {
        return None;
    }
    Some((projection.pane, id))
}

/// A projection the host keeps while the client does not see it: the inline
/// surface under the screen projection, or the hidden one of another window.
fn aside_surface(server: &Server, client: ClientId, sf: &str) -> Option<(Slot, PaneId, SurfaceId)> {
    let c = server.clients.get(client)?;
    let slot = c.tsp.slot_of(sf).filter(|slot| *slot != Slot::Shown)?;
    let aside = c.tsp.slot(slot)?;
    if !client_live(c) || !aside.is_open() {
        return None;
    }
    let state = server.panes.get(aside.pane)?.tsp.as_ref()?;
    if !state.registered
        || !matches!(state.renderer, Renderer::Native | Renderer::Detached)
        || state.switch.is_some()
    {
        return None;
    }
    let id = outer_surface(&aside.outer)?;
    let surface = state.surfaces.get(id)?;
    (surface.is_open() && surface.listens() && surface.wire_id == aside.logical)
        .then_some((slot, aside.pane, id))
}

pub fn client_protocol_fault(server: &mut Server, client: ClientId) {
    cancel_probe_timer(server, client);
    broker::close_projection(server, client);
    if let Some(c) = server.clients.get_mut(client) {
        c.tsp.capability = Capability::Unsupported;
        c.tsp.probe = ProbeRetry::default();
        c.tsp.projection_hello = None;
        c.tsp.confirmed_blobs.clear();
        for request in &mut c.tsp.requests {
            request.completed = true;
            request.hello = None;
        }
        c.tsp.diagnostic = Some("TSP client protocol failure".into());
    }
    broker::recompute(server);
}

fn rebuild_projection(server: &mut Server, client: ClientId) {
    let Some(c) = server.clients.get_mut(client) else {
        return;
    };
    let Some(projection) = c.tsp.projection.as_mut() else {
        return;
    };
    let identity = projection
        .outer
        .rsplit_once(":v")
        .map(|(prefix, _)| prefix)
        .unwrap_or(&projection.outer);
    let identity = format!(
        "{identity}:s{}",
        outer_surface(&projection.outer).map_or(0, |id| id.0)
    );
    if c.tsp.rebuild_attempted && c.tsp.failed_logical.as_deref() == Some(&identity) {
        client_protocol_fault(server, client);
        return;
    }
    c.tsp.rebuild_attempted = true;
    c.tsp.failed_logical = Some(identity);
    projection.failed = true;
    c.tsp.projection_hello = None;
    super::project::close_shown(server, client);
    broker::project_pending(server, client);
}

/// The TSP host lost the outer surface (a page reload that kept the pty):
/// open the projection again with a new hello and a full replay. A host that
/// loses the reopened surface before it acks one frame of it is broken, not
/// reloaded, and falls back to the cell view.
fn reopen_projection(server: &mut Server, client: ClientId) {
    let Some(c) = server.clients.get_mut(client) else {
        return;
    };
    if c.tsp.host_reopen_unacked {
        client_protocol_fault(server, client);
        return;
    }
    c.tsp.host_reopen_unacked = true;
    c.tsp.projection_hello = None;
    broker::close_projection(server, client);
    broker::project_pending(server, client);
}

/// Pop the debts drawn up to `revision`; the last popped sequence is the ack.
fn drawn_prefix(debts: &mut VecDeque<super::broker::DrawDebt>, revision: u64) -> Option<u64> {
    let mut sequence = None;
    while debts.front().is_some_and(|debt| debt.revision <= revision) {
        sequence = debts.pop_front().map(|debt| debt.sequence);
    }
    sequence
}

pub fn release_drawn(server: &mut Server, pane: PaneId) {
    let Some(state) = server.panes.get(pane).and_then(|p| p.tsp.as_ref()) else {
        return;
    };
    if let Some(surface) = state.surfaces.selected() {
        release_surface(server, pane, surface.id);
    }
}

/// Ack the program's frames of `surface_id` that the viewer in use drew.
/// Other viewers may fall behind; they catch up with a replay.
fn release_surface(server: &mut Server, pane: PaneId, surface_id: SurfaceId) {
    let Some(state) = server.panes.get(pane).and_then(|p| p.tsp.as_ref()) else {
        return;
    };
    if !state.registered || state.renderer != Renderer::Native || state.switch.is_some() {
        return;
    }
    let Some(surface) = state
        .surfaces
        .get(surface_id)
        .filter(|surface| surface.listens())
    else {
        return;
    };
    let logical = surface.wire_id.clone();
    let viewers = super::contract::native_viewers(server, pane);
    let Some(active) = super::contract::viewer_in_use(server, &viewers) else {
        return;
    };
    let Some(c) = server.clients.get(active) else {
        return;
    };
    let Some(projection) = c.tsp.projections().find(|p| {
        mapped_surface(server, active, &p.outer)
            .or_else(|| aside_surface(server, active, &p.outer).map(|(_, pane, id)| (pane, id)))
            == Some((pane, surface_id))
    }) else {
        return;
    };
    let drawn = projection.drawn_revision;
    let state = server
        .panes
        .get_mut(pane)
        .and_then(|p| p.tsp.as_mut())
        .expect("pane checked");
    let Some(debts) = state.debts.get_mut(&surface_id) else {
        return;
    };
    if let Some(sequence) = drawn_prefix(debts, drawn) {
        let ack = json!({"ev":"ack","sf":logical,"s":sequence});
        broker::event(server, pane, &ack);
    }
}

/// Ack every outstanding frame without a viewer draw. A stock program is not
/// drawn by anyone (no viewer, or one that needs the grid) and cannot be told
/// to wait, so it must not stall on its credits.
pub fn release_undrawn(server: &mut Server, pane: PaneId) {
    let Some(state) = server.panes.get_mut(pane).and_then(|p| p.tsp.as_mut()) else {
        return;
    };
    let mut acks = Vec::new();
    for (handle, debts) in &mut state.debts {
        let Some(last) = debts.drain(..).next_back() else {
            continue;
        };
        if let Some(surface) = state.surfaces.get(*handle).filter(|s| s.listens()) {
            acks.push(json!({"ev":"ack","sf":surface.wire_id,"s":last.sequence}));
        }
    }
    for ack in acks {
        broker::event(server, pane, &ack);
    }
}

fn accept_blobs(server: &mut Server, client: ClientId, value: &Value) {
    let Some(c) = server.clients.get(client) else {
        return;
    };
    let Some(request) = c.tsp.requests.front() else {
        return;
    };
    if request.completed || request.generation != c.tsp.generation {
        return;
    }
    let RequestOwner::Replay { pane, projection } = request.owner else {
        return;
    };
    if !c
        .tsp
        .projection
        .as_ref()
        .is_some_and(|p| p.pane == pane && p.generation == projection)
    {
        return;
    }
    let Some(have) = value.get("have").and_then(Value::as_array) else {
        return;
    };
    let ids: Vec<String> = have
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let Some(state) = server.panes.get(pane).and_then(|p| p.tsp.as_ref()) else {
        return;
    };
    let verified = state.blobs.have(&ids);
    if let Some(c) = server.clients.get_mut(client) {
        let ClientTspState {
            requests,
            confirmed_blobs,
            ..
        } = &mut c.tsp;
        // The answer covers every asked id: one it leaves out is gone.
        for id in requests.front().into_iter().flat_map(|r| &r.blobs) {
            confirmed_blobs.remove(id);
        }
        confirmed_blobs.extend(verified.into_iter().map(|id| id.to_ascii_lowercase()));
    }
}

pub fn report_view(server: &mut Server, pane: PaneId) {
    let Some(p) = server.panes.get(pane) else {
        return;
    };
    let Some(state) = p
        .tsp
        .as_ref()
        .filter(|s| s.registered && s.switch.is_none())
    else {
        return;
    };
    let Some(surface) = state.surfaces.selected().filter(|s| s.listens()) else {
        return;
    };
    let hello = state
        .leader
        .and_then(|id| server.clients.get(id))
        .and_then(|c| c.tsp.hello());
    let visible = broker::viewers(server, pane)
        .iter()
        .any(|id| server.clients.get(*id).is_some_and(|c| c.tsp.visible));
    let resize = json!({"ev":"resize","sf":surface.wire_id,"cols":p.sx,"cell":hello.and_then(|h| h.cell.as_ref()),"visible":visible});
    let dark = hello.and_then(|h| h.dark);
    let motion = hello.and_then(|h| h.reduce_motion);
    let state = server
        .panes
        .get_mut(pane)
        .and_then(|p| p.tsp.as_mut())
        .expect("pane checked");
    let resized = state.reported_view.as_ref() != Some(&resize);
    let themed = dark.is_some() && state.reported_theme != dark;
    let moved = motion.is_some() && state.reported_motion != motion;
    state.reported_view = Some(resize.clone());
    state.reported_theme = dark;
    state.reported_motion = motion;
    if resized {
        broker::event(server, pane, &resize);
    }
    if themed {
        broker::event(server, pane, &json!({"ev":"theme","dark":dark}));
    }
    if moved {
        broker::event(server, pane, &json!({"ev":"motion","reduce":motion}));
    }
}

fn cache_global(server: &mut Server, client: ClientId, value: &Value) {
    let Some(c) = server.clients.get_mut(client) else {
        return;
    };
    let Capability::V1(hello) = &mut c.tsp.capability else {
        return;
    };
    match value.get("ev").and_then(Value::as_str) {
        Some("theme") => {
            if let Some(dark) = value.get("dark").and_then(Value::as_bool) {
                hello.dark = Some(dark);
            }
        }
        Some("motion") => {
            if let Some(reduce) = value.get("reduce").and_then(Value::as_bool) {
                hello.reduce_motion = Some(reduce);
            }
        }
        // A host setting: the list replaces the hello's.
        Some("features") => {
            let Some(features) = value.get("features").and_then(Value::as_array) else {
                return;
            };
            hello.features = features
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        _ => return,
    }
    broker::recompute(server);
}

fn client_gone(
    server: &mut Server,
    client: ClientId,
    pane: PaneId,
    surface_id: SurfaceId,
    value: &Value,
) {
    let Some(ids) = value.get("ids").and_then(Value::as_array) else {
        return;
    };
    let Some(nodes) = ids
        .iter()
        .map(|id| id.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    if nodes.is_empty() {
        return;
    }
    let lost = server
        .clients
        .get(client)
        .and_then(|c| nodes.iter().find_map(|node| c.tsp.slot_of(node)));
    if let Some(slot) = lost {
        // A host that lost a surface may have lost its blob store with it (a
        // page reload), so no blob it was known to hold is trusted any more.
        if let Some(c) = server.clients.get_mut(client) {
            c.tsp.confirmed_blobs.clear();
        }
        if let Slot::Hidden(generation) = slot {
            // The surface is gone on the host already; nothing to close there.
            broker::drop_hidden(server, client, generation);
        } else {
            reopen_projection(server, client);
        }
        return;
    }
    let Some(state) = server.panes.get_mut(pane).and_then(|p| p.tsp.as_mut()) else {
        return;
    };
    let change = match state.surfaces.evict_nodes(surface_id, &nodes) {
        Ok(change) => change,
        Err(_) => {
            rebuild_projection(server, client);
            return;
        }
    };
    super::lifetime::apply_change(server, pane, change);
}

pub fn client_message(server: &mut Server, client: ClientId, verb: u8, body: &[u8]) {
    if !matches!(verb, b'r' | b'e') {
        return;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        client_protocol_fault(server, client);
        return;
    };
    if !value.is_object() {
        client_protocol_fault(server, client);
        return;
    }
    if verb == b'r' {
        match value.get("r").and_then(Value::as_str) {
            Some("hello") => {
                if let Ok(hello) = serde_json::from_value::<Hello>(value)
                    && let Some(c) = server.clients.get_mut(client)
                {
                    c.tsp.accept_hello(hello);
                }
            }
            Some("blobs") => accept_blobs(server, client, &value),
            _ => {}
        }
        return;
    }
    if value["ev"] == "checkout"
        && value.get("sf").is_none()
        && let Some(shown) = server
            .clients
            .get(client)
            .and_then(|c| c.tsp.projection.as_ref())
    {
        value["sf"] = shown.outer.clone().into();
    }
    let Some(name) = value.get("ev").and_then(Value::as_str) else {
        return;
    };
    if name.starts_with("rmux-") {
        return;
    }
    if matches!(name, "theme" | "motion" | "features") && value.get("sf").is_none() {
        cache_global(server, client, &value);
        return;
    }
    let Some(sf) = value.get("sf").and_then(Value::as_str) else {
        return;
    };
    let Some((pane, surface_id)) = mapped_surface(server, client, sf) else {
        aside_event(server, client, sf, name, &value);
        return;
    };
    match name {
        "ack" => {
            let Some(sequence) = value.get("s").and_then(Value::as_u64) else {
                return;
            };
            let Some(projection) = server
                .clients
                .get_mut(client)
                .and_then(|c| c.tsp.projection.as_mut())
            else {
                return;
            };
            if projection.ack(sequence).is_err() {
                return;
            }
            if let Some(c) = server.clients.get_mut(client) {
                c.tsp.host_reopen_unacked = false;
            }
            release_drawn(server, pane);
            broker::project_pending(server, client);
        }
        "gone" => client_gone(server, client, pane, surface_id, &value),
        _ => client_event(server, client, pane, surface_id, name, &value),
    }
}

/// The host still acks a covered or hidden surface and may evict its nodes;
/// its input events are stale.
fn aside_event(server: &mut Server, client: ClientId, sf: &str, name: &str, value: &Value) {
    let Some((slot, pane, surface_id)) = aside_surface(server, client, sf) else {
        return;
    };
    match name {
        "ack" => {
            let Some(sequence) = value.get("s").and_then(Value::as_u64) else {
                return;
            };
            if server
                .clients
                .get_mut(client)
                .and_then(|c| c.tsp.slot_mut(slot))
                .is_some_and(|p| p.ack(sequence).is_ok())
            {
                release_surface(server, pane, surface_id);
            }
        }
        "gone" => client_gone(server, client, pane, surface_id, value),
        "error" => {
            let projection = server.clients.get(client).and_then(|c| c.tsp.slot(slot));
            if let Some(error) = projection.and_then(|p| p.view_error(value)) {
                broker::event(server, pane, &error);
                return;
            }
            let mapped = projection.map(|p| p.map_error(value));
            if let Some(Ok(Some(error))) = mapped {
                broker::event(server, pane, &error);
            }
            // The host rejects the hidden surface: the next return replays.
            if let Slot::Hidden(generation) = slot {
                broker::close_hidden(server, client, generation);
            } else {
                rebuild_projection(server, client);
            }
        }
        _ => {}
    }
}

fn client_event(
    server: &mut Server,
    client: ClientId,
    pane: PaneId,
    surface_id: SurfaceId,
    name: &str,
    value: &Value,
) {
    if matches!(name, "resize" | "visible") {
        if let Some(c) = server.clients.get_mut(client) {
            if name == "visible" {
                if let Some(visible) = value.get("visible").and_then(Value::as_bool) {
                    c.tsp.visible = visible;
                }
            } else {
                c.tsp.visible = value
                    .get("visible")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
            }
            if name == "resize"
                && let Capability::V1(hello) = &mut c.tsp.capability
                && let Some(cell) = value.get("cell").filter(|cell| valid_cell(cell))
            {
                hello.cell = Some(cell.clone());
            }
        }
        broker::recompute(server);
        report_view(server, pane);
        return;
    }
    if name == "error" {
        let projection = server
            .clients
            .get(client)
            .and_then(|c| c.tsp.projection.as_ref())
            .expect("projection checked");
        if let Some(error) = projection.view_error(value) {
            broker::event(server, pane, &error);
            return;
        }
        match projection.map_error(value) {
            Ok(Some(error)) => broker::event(server, pane, &error),
            Ok(None) => {}
            Err(super::projection::ProjectionError::StatusBar) => {
                if let Some(c) = server.clients.get_mut(client) {
                    c.tsp.bar_failed = true;
                    c.tsp.bar_segs.clear();
                    c.tsp.diagnostic = Some("TSP status bar rejected".into());
                    if let Some(projection) = c.tsp.projection.as_mut() {
                        projection.set_bar(None);
                        projection.reconcile();
                    }
                }
                broker::project_pending(server, client);
                return;
            }
            Err(error) => {
                if let Some(c) = server.clients.get_mut(client) {
                    c.tsp.diagnostic = Some(format!("TSP projection error mapping: {error}"));
                }
            }
        }
        rebuild_projection(server, client);
        return;
    }
    // Any other name is the program's to understand, except the ones the
    // broker itself tells the program: a viewer must not speak for all.
    if matches!(name, "theme" | "motion" | "features") {
        return;
    }
    if server
        .clients
        .get(client)
        .is_none_or(|c| c.flags.contains(ClientFlags::READONLY))
    {
        return;
    }
    if matches!(name, "edit" | "send" | "undo")
        && !server
            .panes
            .get(pane)
            .and_then(|p| p.tsp.as_ref())
            .and_then(|state| state.program_hello.get("features"))
            .and_then(Value::as_array)
            .is_some_and(|features| features.iter().any(|feature| feature == name))
    {
        return;
    }
    if let Some(c) = server.clients.get(client) {
        if c.prompt.is_some() {
            let prompt_id = format!("rmux:prompt:{}", c.prompt.generation());
            if matches!(name, "edit" | "send" | "undo")
                && value.get("id").and_then(Value::as_str) == Some(&prompt_id)
            {
                crate::ui::status::status_prompt_native_event(server, client, name, value);
            }
            return;
        }
    }
    if let Some(id) = value.get("id").and_then(Value::as_str).filter(|id| {
        *id == super::status_bar::BAR_ID
            || id.starts_with("rmux:bar:")
            || id.starts_with("rmux:prompt:")
    }) {
        if name == "action"
            && value.get("act").and_then(Value::as_str) == Some(super::status_bar::BAR_ACTION)
        {
            super::status_bar::click(server, client, id);
        }
        return;
    }
    let Some(routed) = server
        .clients
        .get(client)
        .and_then(|c| c.tsp.projection.as_ref())
        .and_then(|p| p.route_event(value))
    else {
        return;
    };
    // An event about a node the program has since deleted is stale.
    let stale = match routed.get("id") {
        None => false,
        Some(id) => !id.as_str().is_some_and(|id| {
            server
                .panes
                .get(pane)
                .and_then(|p| p.tsp.as_ref())
                .and_then(|state| state.surfaces.get(surface_id))
                .is_some_and(|surface| surface.document.has(id))
        }),
    };
    if stale {
        return;
    }
    broker::event(server, pane, &routed);
}

fn valid_cell(cell: &Value) -> bool {
    ["w", "h"].iter().all(|key| {
        cell.get(key)
            .and_then(Value::as_f64)
            .is_some_and(|n| n.is_finite() && n > 0.0)
    })
}

#[cfg(test)]
mod tests {
    use super::super::{
        broker::{DrawDebt, PaneTspState},
        projection::Projection,
        wire::Frame,
    };
    use super::*;
    use crate::{
        client::Client,
        ids::SessionId,
        model::{session, spawn::SpawnFlags, window},
    };
    use rmux_tty::tty::{Tty, TtyHostInfo};
    use std::os::fd::AsFd;

    fn fixture() -> (Server, PaneId, SessionId, SurfaceId) {
        let mut server = Server::new();
        let options = server.options.create(Some(server.options.global_s));
        let session = session::session_create(
            &mut server,
            session::SessionCreate {
                prefix: None,
                name: Some(b"routing".to_vec()),
                cwd: b"/".to_vec(),
                environment: crate::options::environment::Environment::default(),
                options,
                termios: None,
            },
        );
        let window = window::window_create(&mut server, 80, 24, 0, 0).unwrap();
        let pane =
            window::window_add_pane(&mut server, window, None, 0, SpawnFlags::default()).unwrap();
        server.windows.get_mut(window).unwrap().active = Some(pane);
        crate::layout::init(&mut server, window, pane);
        let link = session::session_attach(&mut server, session, window, 0).unwrap();
        session::session_set_current(&mut server, session, Some(link));
        let mut state = PaneTspState {
            registered: true,
            renderer: Renderer::Native,
            program_hello: json!({"q":"hello","v":[1],"features":[crate::tsp::wire::BROKER_FEATURE,"edit"]}),
            ..PaneTspState::default()
        };
        let id = state
            .surfaces
            .open(&json!({"id":"logical","mode":"screen"}), None)
            .unwrap()
            .opened
            .unwrap();
        let frame = Frame {
            sf: "logical".into(),
            s: 7,
            ops: vec![
                json!(["add","edit","logical",null,{"id":"edit","k":"editor","p":{"text":"draft"}}]),
            ],
        };
        assert!(
            state
                .surfaces
                .get_mut(id)
                .unwrap()
                .document
                .apply_frame(&frame, 0)
                .unwrap()
                .errors
                .is_empty()
        );
        state.debts.insert(
            id,
            VecDeque::from([DrawDebt {
                revision: 1,
                sequence: 7,
            }]),
        );
        server.panes.get_mut(pane).unwrap().tsp = Some(state);
        (server, pane, session, id)
    }

    fn add_client(server: &mut Server, session: SessionId) -> ClientId {
        let (_master, slave, _) = rmux_sys::pty::openpty().unwrap();
        let tio = rmux_sys::TermiosState::get(slave.as_fd()).unwrap();
        let mut tty = Tty::new(slave, tio, TtyHostInfo::default());
        let caps = [
            "am=1",
            "clear=C",
            "cup=<p%p1%d,%p2%d>",
            "csr=<r%p1%d,%p2%d>",
            "cud1=D",
            "cub1=L",
            "cuf1=R",
            "cuu1=U",
            "cnorm=N",
            "civis=I",
            "sgr0=Z",
        ]
        .iter()
        .map(|s| rmux_util::bytes::ByteString::from(*s))
        .collect();
        tty.open(
            &mut server.tparm,
            b"fixture",
            &caps,
            &rmux_tty::tty::TtyOptions::default(),
            None,
        )
        .unwrap();
        tty.flags_mut().insert(TtyFlags::STARTED);
        tty.set_size(80, 24, 0, 0);
        let generation = tty.protocol_generation();
        let mut c = Client::new(None, (0, 0));
        c.session = Some(session);
        c.flags.insert(ClientFlags::ATTACHED);
        c.tsp.invalidate(generation);
        c.tsp.capability = Capability::V1(
            serde_json::from_value(json!({"v":1,"kinds":["col","editor"],"credits":2})).unwrap(),
        );
        c.tsp.visible = true;
        c.tsp.generation = generation;
        c.tty = Some(tty);
        let id = server.clients.insert(c).unwrap();
        server.client_order.push_back(id);
        id
    }

    fn projection(
        server: &mut Server,
        client: ClientId,
        pane: PaneId,
        surface: SurfaceId,
    ) -> String {
        let generation = {
            let c = server.clients.get_mut(client).unwrap();
            c.tsp.projection_generation += 1;
            c.tsp.projection_generation
        };
        let outer = format!("rmux:c{:?}:p0:v{}:s{}", client, generation, surface.0);
        let mut projection = Projection::new(pane, "logical", &outer, generation, 2);
        let confirmed = server
            .clients
            .get(client)
            .unwrap()
            .tsp
            .confirmed_blobs
            .clone();
        let state = server.panes.get_mut(pane).unwrap().tsp.as_mut().unwrap();
        let revision = state.surfaces.get(surface).unwrap().document.revision;
        let (_, coverage) = projection
            .next_messages(
                &state.surfaces.get(surface).unwrap().document,
                &mut state.blobs,
                &confirmed,
                &json!({}),
                0,
            )
            .unwrap()
            .unwrap();
        projection.note_enqueued(coverage.sequence);
        if let Some(debt) = state.debts.get_mut(&surface) {
            for entry in debt.iter_mut() {
                if entry.revision == 0 || entry.revision > revision {
                    entry.revision = revision.max(1);
                }
            }
        }
        server.clients.get_mut(client).unwrap().tsp.projection = Some(projection);
        outer
    }

    fn event(server: &mut Server, client: ClientId, value: Value) {
        client_message(server, client, b'e', &serde_json::to_vec(&value).unwrap());
    }

    /// A host setting changes what the host offers: the pane's contract
    /// follows, as it does for a viewer with another hello.
    #[test]
    fn features_event_replaces_what_the_viewer_offers() {
        let (mut server, pane, session, _) = fixture();
        let client = add_client(&mut server, session);
        let offered = |server: &Server| {
            crate::tsp::contract::display_contract(server, pane)
                .0
                .map(|c| (c.features.contains("tray"), c.features.contains("styles")))
        };
        let Capability::V1(hello) = &mut server.clients.get_mut(client).unwrap().tsp.capability
        else {
            panic!("fixture hello")
        };
        hello.features = ["styles", "tray"].into_iter().collect();
        assert_eq!(offered(&server), Some((true, true)));
        event(
            &mut server,
            client,
            json!({"ev":"features","features":["styles"]}),
        );
        assert_eq!(offered(&server), Some((false, true)));
        event(
            &mut server,
            client,
            json!({"ev":"features","features":["styles","tray"]}),
        );
        assert_eq!(offered(&server), Some((true, true)));
    }

    #[test]
    fn drawn_prefix_pops_the_cumulative_prefix() {
        let mut debts = VecDeque::from([
            DrawDebt {
                revision: 1,
                sequence: 5,
            },
            DrawDebt {
                revision: 4,
                sequence: 99,
            },
        ]);
        assert_eq!(drawn_prefix(&mut debts, 0), None);
        assert_eq!(debts.len(), 2);
        assert_eq!(drawn_prefix(&mut debts, 1), Some(5));
        assert_eq!(debts.len(), 1);
        assert_eq!(drawn_prefix(&mut debts, 9), Some(99));
        assert!(debts.is_empty());
        assert_eq!(drawn_prefix(&mut debts, 9), None);
    }

    #[test]
    fn ack_follows_the_viewer_in_use_and_future_ack_never_reaches_program() {
        let (mut server, pane, session, surface) = fixture();
        let a = add_client(&mut server, session);
        let b = add_client(&mut server, session);
        server.clients.get_mut(a).unwrap().activity_time = (2, 0);
        server.clients.get_mut(b).unwrap().activity_time = (1, 0);
        let sa = projection(&mut server, a, pane, surface);
        release_drawn(&mut server, pane);
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        let sb = projection(&mut server, b, pane, surface);
        event(&mut server, a, json!({"ev":"ack","sf":sa,"s":99}));
        assert_eq!(
            server
                .clients
                .get(a)
                .unwrap()
                .tsp
                .projection
                .as_ref()
                .unwrap()
                .drawn_revision,
            0
        );
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        event(&mut server, b, json!({"ev":"ack","sf":sb,"s":1}));
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        event(&mut server, a, json!({"ev":"ack","sf":sa,"s":1}));
        assert_eq!(
            server.panes.get(pane).unwrap().output,
            WireMessage::json(b'e', &json!({"ev":"ack","sf":"logical","s":7})).encode()
        );
        assert_eq!(
            server.panes.get(pane).unwrap().tsp.as_ref().unwrap().debts[&surface].len(),
            0
        );
    }

    #[test]
    fn absent_viewers_and_hidden_or_replaced_surface_keep_debt() {
        let (mut server, pane, session, surface) = fixture();
        release_drawn(&mut server, pane);
        assert_eq!(
            server.panes.get(pane).unwrap().tsp.as_ref().unwrap().debts[&surface].len(),
            1
        );
        let client = add_client(&mut server, session);
        let outer = projection(&mut server, client, pane, surface);
        let state = server.panes.get_mut(pane).unwrap().tsp.as_mut().unwrap();
        state.surfaces.close("logical", false);
        let new_surface = state
            .surfaces
            .open(&json!({"id":"logical","mode":"screen"}), None)
            .unwrap()
            .opened
            .unwrap();
        assert_ne!(surface, new_surface);
        event(&mut server, client, json!({"ev":"ack","sf":outer,"s":1}));
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        assert_eq!(
            server
                .clients
                .get(client)
                .unwrap()
                .tsp
                .projection
                .as_ref()
                .unwrap()
                .drawn_revision,
            0
        );
    }

    #[test]
    fn mutation_checks_readonly_node_and_selected_window() {
        let (mut server, pane, session, surface) = fixture();
        let client = add_client(&mut server, session);
        let sf = projection(&mut server, client, pane, surface);
        server
            .clients
            .get_mut(client)
            .unwrap()
            .flags
            .insert(ClientFlags::READONLY);
        event(
            &mut server,
            client,
            json!({"ev":"edit","sf":sf,"id":"edit","text":"blocked"}),
        );
        server
            .clients
            .get_mut(client)
            .unwrap()
            .flags
            .remove(ClientFlags::READONLY);
        event(
            &mut server,
            client,
            json!({"ev":"edit","sf":sf,"id":"missing","text":"blocked"}),
        );
        event(
            &mut server,
            client,
            json!({"ev":"edit","sf":"stale","id":"edit","text":"blocked"}),
        );
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        let other = window::window_create(&mut server, 80, 24, 0, 0).unwrap();
        let link = session::session_attach(&mut server, session, other, 1).unwrap();
        server.sessions.get_mut(session).unwrap().current = Some(link);
        event(
            &mut server,
            client,
            json!({"ev":"edit","sf":sf,"id":"edit","text":"blocked"}),
        );
        assert!(server.panes.get(pane).unwrap().output.is_empty());
    }

    /// The broker keeps no list of the events a program understands.
    #[test]
    fn any_viewer_event_reaches_the_program_unless_readonly() {
        let (mut server, pane, session, surface) = fixture();
        let client = add_client(&mut server, session);
        let sf = projection(&mut server, client, pane, surface);
        let comment = json!({"ev":"comment","sf":sf,"id":"edit","quote":"dra","at":0,"note":"why"});
        server
            .clients
            .get_mut(client)
            .unwrap()
            .flags
            .insert(ClientFlags::READONLY);
        event(&mut server, client, comment.clone());
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        server
            .clients
            .get_mut(client)
            .unwrap()
            .flags
            .remove(ClientFlags::READONLY);
        // What the broker tells the program itself is not a viewer's to say.
        for name in ["features", "theme", "rmux-view", "rmux-later"] {
            event(
                &mut server,
                client,
                json!({"ev":name,"sf":sf,"features":["flow"]}),
            );
        }
        event(
            &mut server,
            client,
            json!({"ev":"comment","sf":sf,"id":"missing"}),
        );
        // `undo` is not in the program's hello.
        event(
            &mut server,
            client,
            json!({"ev":"undo","sf":sf,"id":"edit"}),
        );
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        event(&mut server, client, comment);
        let heard =
            json!({"ev":"comment","sf":"logical","id":"edit","quote":"dra","at":0,"note":"why"});
        assert_eq!(
            server.panes.get(pane).unwrap().output,
            WireMessage::json(b'e', &heard).encode()
        );
    }

    #[test]
    fn checkout_with_or_without_a_surface_reaches_the_shown_program() {
        let (mut server, pane, session, surface) = fixture();
        let client = add_client(&mut server, session);
        let sf = projection(&mut server, client, pane, surface);
        for report in [
            json!({"ev":"checkout","shown":true}),
            json!({"ev":"checkout","sf":sf,"shown":false}),
        ] {
            let expected = json!({"ev":"checkout","sf":"logical","shown":report["shown"]});
            event(&mut server, client, report);
            let output = &mut server.panes.get_mut(pane).unwrap().output;
            assert_eq!(*output, WireMessage::json(b'e', &expected).encode());
            output.clear();
        }
        event(
            &mut server,
            client,
            json!({"ev":"checkout","sf":"stale","shown":true}),
        );
        server
            .clients
            .get_mut(client)
            .unwrap()
            .flags
            .insert(ClientFlags::READONLY);
        event(&mut server, client, json!({"ev":"checkout","shown":true}));
        assert!(server.panes.get(pane).unwrap().output.is_empty());
    }

    #[test]
    fn root_mapping_never_rewrites_arbitrary_values() {
        let (mut server, pane, session, surface) = fixture();
        let client = add_client(&mut server, session);
        let sf = projection(&mut server, client, pane, surface);
        event(
            &mut server,
            client,
            json!({"ev":"action","sf":sf,"id":sf,"act":"pick","value":sf,"values":{"sf":sf}}),
        );
        assert_eq!(server.panes.get(pane).unwrap().output, WireMessage::json(b'e', &json!({"ev":"action","sf":"logical","id":"logical","act":"pick","value":sf,"values":{"sf":sf}})).encode());
    }

    /// Fire the client's pending probe timer: a deadline or a retry.
    fn fire_probe_timer(server: &mut Server, client: ClientId) {
        let timer = server
            .clients
            .get(client)
            .unwrap()
            .tsp
            .timer
            .expect("a probe timer");
        let crate::server::event_loop::LoopAction::Deferred(id) =
            *server.event_loop.timer_action(timer).unwrap()
        else {
            panic!("typed timeout")
        };
        server.deferred.remove(&id).unwrap()(server);
    }

    fn probes_sent(server: &Server, client: ClientId) -> usize {
        server
            .clients
            .get(client)
            .unwrap()
            .tsp
            .requests
            .iter()
            .filter(|r| r.owner == RequestOwner::Detection)
            .count()
    }

    #[test]
    fn timed_out_probe_falls_back_and_a_late_hello_revives_it() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        let token = server
            .clients
            .get(client)
            .unwrap()
            .tsp
            .requests
            .front()
            .unwrap()
            .token;
        fire_probe_timer(&mut server, client);
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no");
        assert!(c.tsp.probe.unanswered);
        assert!(c.tsp.timer.is_some(), "a retry is scheduled");
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1,"kinds":["editor"],"credits":2}"#,
        );
        assert_eq!(
            server
                .clients
                .get(client)
                .unwrap()
                .tsp
                .requests
                .front()
                .unwrap()
                .token,
            token
        );
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        let c = server.clients.get(client).unwrap();
        assert!(c.tsp.requests.is_empty());
        assert_eq!(c.tsp.format(), "v1");
        assert!(c.tsp.timer.is_none(), "the retry is cancelled");
    }

    #[test]
    fn unanswered_probe_is_retried_on_the_backoff_then_gives_up() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        assert_eq!(probes_sent(&server, client), 1);
        for retry in 1..=PROBE_RETRY_DELAYS.len() {
            fire_probe_timer(&mut server, client); // the deadline
            assert_eq!(server.clients.get(client).unwrap().tsp.format(), "no");
            fire_probe_timer(&mut server, client); // the retry
            let c = server.clients.get(client).unwrap();
            assert_eq!(probes_sent(&server, client), 1 + retry);
            assert_eq!(c.tsp.probe.timed, retry);
            assert_eq!(c.tsp.format(), "no", "a retry never shows pending");
            assert!(!c.tsp.probe.unanswered);
            assert!(c.tsp.timer.is_some(), "the retry has a deadline");
        }
        fire_probe_timer(&mut server, client);
        let c = server.clients.get(client).unwrap();
        assert!(c.tsp.timer.is_none(), "the budget is spent");
        assert!(c.tsp.probe.unanswered);
        assert_eq!(c.tsp.format(), "no");
    }

    #[test]
    fn input_after_an_unanswered_probe_retries_once() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 0, "nothing without a probe");
        probe_client(&mut server, client);
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 1, "the probe is outstanding");
        fire_probe_timer(&mut server, client);
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 2);
        let c = server.clients.get(client).unwrap();
        assert!(c.tsp.probe.on_activity);
        assert_eq!(c.tsp.probe.timed, 0, "the timed budget is untouched");
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 2, "once only");
        fire_probe_timer(&mut server, client);
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 2);
        fire_probe_timer(&mut server, client);
        assert_eq!(probes_sent(&server, client), 3, "the timed retries go on");
        assert_eq!(server.clients.get(client).unwrap().tsp.probe.timed, 1);
    }

    #[test]
    fn da1_without_hello_is_final_with_no_retry() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no");
        assert!(c.tsp.timer.is_none());
        assert!(!c.tsp.probe.unanswered);
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 0);
        // A DA1 that arrives after the deadline is just as final.
        probe_client(&mut server, client);
        fire_probe_timer(&mut server, client);
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no");
        assert!(c.tsp.timer.is_none(), "the retry is cancelled");
        client_activity(&mut server, client);
        assert_eq!(probes_sent(&server, client), 0);
    }

    #[test]
    fn no_tsp_client_is_never_probed_and_shows_text() {
        let (mut server, pane, session, _) = fixture();
        let client = add_client(&mut server, session);
        let c = server.clients.get_mut(client).unwrap();
        c.tsp.capability = Capability::Unknown;
        c.flags.insert(ClientFlags::NO_TSP);
        client_sync(&mut server, client);
        assert_eq!(probes_sent(&server, client), 0);
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no");
        assert!(c.tsp.timer.is_none());
        assert_eq!(crate::tsp::contract::desired_view(&server, pane), "ansi");
    }

    #[test]
    fn no_tsp_flag_closes_the_native_view_and_clearing_it_probes_again() {
        let (mut server, pane, session, surface) = fixture();
        let client = add_client(&mut server, session);
        projection(&mut server, client, pane, surface);
        assert_eq!(crate::tsp::contract::desired_view(&server, pane), "native");
        crate::client::flags::set_flags(&mut server, client, b"no-tsp");
        let c = server.clients.get(client).unwrap();
        assert!(c.tsp.projection.is_none());
        assert_eq!(c.tsp.format(), "no");
        assert_eq!(probes_sent(&server, client), 0);
        assert_eq!(crate::tsp::contract::desired_view(&server, pane), "ansi");
        crate::client::flags::set_flags(&mut server, client, b"!no-tsp");
        assert_eq!(probes_sent(&server, client), 1);
        assert_eq!(crate::tsp::contract::desired_view(&server, pane), "pending");
    }

    #[test]
    fn a_hello_after_no_tsp_is_set_does_not_make_the_client_native() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        crate::client::flags::set_flags(&mut server, client, b"no-tsp");
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1,"kinds":["editor"],"credits":2}"#,
        );
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no");
        assert!(c.tsp.timer.is_none());
    }

    #[test]
    fn protocol_fault_after_an_unanswered_probe_ends_the_retries() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        fire_probe_timer(&mut server, client);
        assert!(server.clients.get(client).unwrap().tsp.probe.unanswered);
        client_protocol_fault(&mut server, client);
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no");
        assert_eq!(c.tsp.probe, ProbeRetry::default());
        assert!(c.tsp.timer.is_none(), "the retry is cancelled");
        let before = probes_sent(&server, client);
        client_activity(&mut server, client);
        assert_eq!(
            probes_sent(&server, client),
            before,
            "input after a fault sends nothing"
        );
    }

    #[test]
    fn answer_to_a_superseded_probe_does_not_count() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        fire_probe_timer(&mut server, client);
        fire_probe_timer(&mut server, client);
        assert_eq!(probes_sent(&server, client), 2);
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1,"kinds":["editor"],"credits":2}"#,
        );
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "no", "the first probe's answer is stale");
        assert_eq!(probes_sent(&server, client), 1);
        assert!(c.tsp.timer.is_some(), "the newest probe keeps its deadline");
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1,"kinds":["editor"],"credits":2}"#,
        );
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        let c = server.clients.get(client).unwrap();
        assert_eq!(c.tsp.format(), "v1");
        assert!(c.tsp.timer.is_none());
    }

    #[test]
    fn discovery_fifo_cannot_complete_tsp_and_live_projection_skips_probe() {
        let (mut server, pane, session, surface) = fixture();
        let client = add_client(&mut server, session);
        server
            .clients
            .get_mut(client)
            .unwrap()
            .tty
            .as_mut()
            .unwrap()
            .queue_da1(
                Da1Owner::Discovery,
                ProtocolTransaction::new(Vec::new()).control(),
            )
            .unwrap();
        probe_client(&mut server, client);
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1,"kinds":["editor"],"credits":2}"#,
        );
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        assert_eq!(server.clients.get(client).unwrap().tsp.format(), "unknown");
        client_sentinel(&mut server, client, b"\x1b[?1;2c");
        assert_eq!(server.clients.get(client).unwrap().tsp.format(), "v1");
        assert!(server.clients.get(client).unwrap().tsp.timer.is_none());
        projection(&mut server, client, pane, surface);
        probe_client(&mut server, client);
        assert!(server.clients.get(client).unwrap().tsp.requests.is_empty());
    }

    #[test]
    fn stale_timer_and_dead_tty_cannot_mutate_a_new_generation() {
        let (mut server, _, session, _) = fixture();
        let client = add_client(&mut server, session);
        probe_client(&mut server, client);
        let timer = server.clients.get(client).unwrap().tsp.timer.unwrap();
        let crate::server::event_loop::LoopAction::Deferred(id) =
            *server.event_loop.timer_action(timer).unwrap()
        else {
            panic!("typed timeout")
        };
        let callback = server.deferred.remove(&id).unwrap();
        server.clients.get_mut(client).unwrap().tsp.invalidate(2);
        callback(&mut server);
        assert_eq!(server.clients.get(client).unwrap().tsp.format(), "unknown");
        server
            .clients
            .get_mut(client)
            .unwrap()
            .flags
            .insert(ClientFlags::DEAD);
        client_sync(&mut server, client);
        assert!(server.clients.get(client).unwrap().tsp.requests.is_empty());
        assert!(server.clients.get(client).unwrap().tsp.timer.is_none());
    }

    #[test]
    fn malformed_reply_unknown_event_and_unowned_hello_are_consumed() {
        let (mut server, pane, session, _) = fixture();
        let client = add_client(&mut server, session);
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1,"credits":2}"#,
        );
        assert_eq!(server.clients.get(client).unwrap().tsp.format(), "v1");
        client_message(
            &mut server,
            client,
            b'e',
            br#"{"ev":"unknown","text":"never type"}"#,
        );
        client_message(&mut server, client, b'?', b"raw text");
        assert!(server.panes.get(pane).unwrap().output.is_empty());
        client_message(
            &mut server,
            client,
            b'r',
            br#"{"r":"hello","v":1} trailing"#,
        );
        assert_eq!(server.clients.get(client).unwrap().tsp.format(), "no");
        let output = &server.panes.get(pane).unwrap().output;
        assert!(output.is_empty() || output.starts_with(b"\x1b_tsp;e;"));
        assert!(
            !output
                .windows(b"trailing".len())
                .any(|bytes| bytes == b"trailing")
        );
    }
}
