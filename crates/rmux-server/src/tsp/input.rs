// Ported from tmux server-client.c, window.c @ 8f25579c
use super::broker::{PaneTspState, Renderer};
use crate::{
    ids::{ClientId, PaneId},
    model::Server,
};
pub const INPUT_LIMIT: usize = 64 * 1024;
pub fn hold_bytes(
    server: &mut Server,
    pane: PaneId,
    client: Option<ClientId>,
    bytes: &[u8],
) -> bool {
    let Some(state) = server.panes.get_mut(pane).and_then(|p| p.tsp.as_mut()) else {
        return false;
    };
    if state.renderer != Renderer::Switching {
        return false;
    }
    state.held_bytes += bytes.len();
    state.held.push_back((client, bytes.to_vec()));
    let ids: Vec<_> = server
        .client_order
        .iter()
        .copied()
        .filter(|id| input_pane(server, *id) == Some(pane))
        .collect();
    for id in ids {
        client_read_bound(server, id);
    }
    true
}
pub fn release_input(server: &mut Server, pane: PaneId) {
    let Some(p) = server.panes.get_mut(pane) else {
        return;
    };
    let Some(state) = p.tsp.as_mut() else { return };
    while let Some((_, bytes)) = state.held.pop_front() {
        p.output.extend_from_slice(&bytes);
    }
    state.held_bytes = 0;
    let deferred = std::mem::take(&mut state.deferred_input);
    for callback in deferred {
        callback(server);
    }
    let ids: Vec<_> = server.client_order.iter().copied().collect();
    for id in ids {
        client_read_bound(server, id);
        crate::server::event_loop::schedule_deferred(
            server,
            std::time::Duration::ZERO,
            Box::new(move |server| crate::client::tty_io::drain_input(server, id)),
        );
    }
}
fn input_pane(server: &Server, id: ClientId) -> Option<PaneId> {
    super::contract::client_pane(server, id)
}
fn ordinary_len(tty: &rmux_tty::tty::Tty) -> usize {
    if tty.protocol_partial() {
        0
    } else {
        tty.input_len()
    }
}
fn ordinary_buffered(server: &Server, pane: PaneId) -> usize {
    server
        .client_order
        .iter()
        .copied()
        .filter(|id| input_pane(server, *id) == Some(pane))
        .filter_map(|id| server.clients.get(id)?.tty.as_ref())
        .map(ordinary_len)
        .sum()
}
pub fn input_available(server: &Server, pane: PaneId) -> usize {
    let Some(state) = server
        .panes
        .get(pane)
        .and_then(|p| p.tsp.as_ref())
        .filter(|s| s.renderer == Renderer::Switching)
    else {
        return usize::MAX;
    };
    INPUT_LIMIT.saturating_sub(
        state.held_bytes + state.pending_input_bytes + ordinary_buffered(server, pane),
    )
}
pub fn reserve_input(server: &mut Server, pane: PaneId, bytes: usize) -> bool {
    if bytes > input_available(server, pane) {
        return false;
    }
    if let Some(state) = server
        .panes
        .get_mut(pane)
        .and_then(|p| p.tsp.as_mut())
        .filter(|s| s.renderer == Renderer::Switching)
    {
        state.pending_input_bytes += bytes;
    }
    true
}
pub fn reserve_decoded_input(
    server: &mut Server,
    pane: PaneId,
    client: ClientId,
    consumed: usize,
    encoded_bytes: usize,
) -> bool {
    let own = server
        .clients
        .get(client)
        .and_then(|c| c.tty.as_ref())
        .map_or(0, ordinary_len);
    let buffered = ordinary_buffered(server, pane).saturating_sub(consumed.min(own));
    let Some(state) = server
        .panes
        .get_mut(pane)
        .and_then(|p| p.tsp.as_mut())
        .filter(|s| s.renderer == Renderer::Switching)
    else {
        return true;
    };
    if encoded_bytes
        > INPUT_LIMIT.saturating_sub(state.held_bytes + state.pending_input_bytes + buffered)
    {
        return false;
    }
    state.pending_input_bytes += encoded_bytes;
    true
}
pub fn defer_input(server: &mut Server, pane: PaneId, callback: super::broker::DeferredUi) -> bool {
    let Some(state) = server
        .panes
        .get_mut(pane)
        .and_then(|p| p.tsp.as_mut())
        .filter(|s| s.renderer == Renderer::Switching)
    else {
        return false;
    };
    state.deferred_input.push(callback);
    true
}
pub fn release_reservation(server: &mut Server, pane: PaneId, bytes: usize) {
    if let Some(state) = server.panes.get_mut(pane).and_then(|p| p.tsp.as_mut()) {
        state.pending_input_bytes = state.pending_input_bytes.saturating_sub(bytes);
    }
}
pub fn client_can_decode(server: &Server, id: ClientId) -> bool {
    let Some(pane) = input_pane(server, id) else {
        return true;
    };
    let Some(state) = server
        .panes
        .get(pane)
        .and_then(|p| p.tsp.as_ref())
        .filter(|s| s.renderer == Renderer::Switching)
    else {
        return true;
    };
    server
        .clients
        .get(id)
        .and_then(|c| c.tty.as_ref())
        .is_some_and(|tty| tty.protocol_partial())
        || state.held_bytes + state.pending_input_bytes < INPUT_LIMIT
}
pub fn client_read_bound(server: &mut Server, id: ClientId) {
    let budget = input_pane(server, id).and_then(|pane| {
        let state = server
            .panes
            .get(pane)?
            .tsp
            .as_ref()
            .filter(|s| s.renderer == Renderer::Switching)?;
        let buffered = ordinary_buffered(server, pane);
        let own = server.clients.get(id)?.tty.as_ref()?.input_len();
        let remaining =
            INPUT_LIMIT.saturating_sub(state.held_bytes + state.pending_input_bytes + buffered);
        Some((own + remaining, remaining == 0))
    });
    if let Some(tty) = server.clients.get_mut(id).and_then(|c| c.tty.as_mut()) {
        let protocol = tty.protocol_partial();
        tty.set_read_limit(if protocol {
            None
        } else {
            budget.map(|(limit, _)| limit)
        });
        tty.set_read_paused(!protocol && budget.is_some_and(|(_, full)| full));
    }
}
pub fn pane_cell_ready(server: &Server, pane: PaneId) -> bool {
    server
        .panes
        .get(pane)
        .and_then(|p| p.tsp.as_ref())
        .is_none_or(|s| s.stock || s.renderer == Renderer::Ansi)
}
pub fn defer_cell_ui(
    server: &mut Server,
    pane: PaneId,
    callback: Box<dyn FnOnce(&mut Server)>,
) -> bool {
    if pane_cell_ready(server, pane) {
        return false;
    }
    if server
        .panes
        .get(pane)
        .and_then(|p| p.tsp.as_ref())
        .is_some_and(|s| s.program_exited)
    {
        if let Some(state) = server.panes.get_mut(pane).and_then(|p| p.tsp.as_mut()) {
            state.renderer = Renderer::Ansi;
            state.contract = None;
        }
        let clients: Vec<_> = server
            .client_order
            .iter()
            .copied()
            .filter(|id| {
                server
                    .clients
                    .get(*id)
                    .is_some_and(|c| c.tsp.projections().any(|p| p.pane == pane))
            })
            .collect();
        for client in clients {
            super::project::close_pane_projection(server, client, pane);
        }
        callback(server);
        return true;
    }
    let Some(p) = server.panes.get_mut(pane) else {
        return false;
    };
    let s = p.tsp.get_or_insert_with(PaneTspState::default);
    s.ui_pending = true;
    s.deferred_ui.push(callback);
    super::contract::recompute(server);
    true
}
/// The generation and coordinate space a real tty mouse report belongs to.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct OverlayTarget {
    generation: u64,
    pub pixels: bool,
}

pub(crate) fn overlay_target(c: &crate::client::Client) -> Option<OverlayTarget> {
    let v = c.tsp.projection.as_ref().filter(|v| v.is_overlay())?;
    let mode = c.tty.as_ref()?.mode();
    Some(OverlayTarget {
        generation: v.generation,
        pixels: mode.contains(rmux_emu::screen::ScreenMode::MOUSE_PIXELS),
    })
}

/// Consume only actual tty reports, never the status bar's synthetic clicks.
/// A stale report must not reach either a new pane or its mouse bindings.
pub(crate) fn overlay_mouse(
    server: &mut Server,
    id: ClientId,
    target: Option<OverlayTarget>,
    mouse: &rmux_util::key::MouseEvent,
    raw: &[u8],
) -> bool {
    use crate::{client::ClientFlags, model::PaneFlags};
    use rmux_emu::screen::ScreenMode;
    let Some(c) = server.clients.get(id) else {
        return true;
    };
    let Some(OverlayTarget { pixels, .. }) = target else {
        return overlay_target(c).is_some();
    };
    if target != overlay_target(c)
        || c.flags.contains(ClientFlags::READONLY)
        || c.prompt.is_some()
        || c.tsp.transition_pane.is_some()
        || !matches!(mouse.sgr_type, b'M' | b'm')
    {
        return true;
    }
    let v = c.tsp.projection.as_ref().expect("overlay checked");
    let pane = v.pane;
    let Some(p) = server.panes.get(pane) else {
        return true;
    };
    if !v.is_open()
        || input_pane(server, id) != Some(pane)
        || p.fd.is_none()
        || p.flags.contains(PaneFlags::INPUTOFF)
        || !p.modes.is_empty()
        || p.prompt.is_some()
        || server
            .windows
            .get(p.window)
            .is_some_and(|w| w.menu_active || w.menu.is_some())
        || !p.base.mode.intersects(ScreenMode::ALL_MOUSE_MODES)
        || p.base.mode.contains(ScreenMode::MOUSE_PIXELS) != pixels
    {
        return true;
    }
    // The native strip owns everything below the pane. Cells have already
    // been rebased by the decoder; pixels are still in the host's units.
    let over_pane = if pixels {
        let origin = u32::from(c.tsp.hello().and_then(|h| h.term.as_deref()) != Some("tern"));
        super::project::cell_pixels(c).is_none_or(|(w, h)| {
            mouse.x.saturating_sub(origin) < p.sx.saturating_mul(w)
                && mouse.y.saturating_sub(origin) < p.sy.saturating_mul(h)
        })
    } else {
        mouse.x < p.sx && mouse.y < p.sy
    };
    if over_pane {
        let _ = crate::model::pane::pane_input_bytes(server, pane, Some(id), raw);
    }
    true
}

pub fn native_client(server: &Server, id: ClientId) -> bool {
    server.clients.get(id).is_some_and(|c| {
        c.tsp.transition_pane.is_some()
            || c.tsp
                .projection
                .as_ref()
                .is_some_and(|p| p.is_open_or_opening())
    })
}
pub fn native_pane_client(client: &crate::client::Client, pane: PaneId) -> bool {
    client.tsp.transition_pane == Some(pane)
        || client
            .tsp
            .projection
            .as_ref()
            .is_some_and(|p| p.pane == pane && p.is_open_or_opening())
}
