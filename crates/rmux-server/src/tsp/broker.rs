// Ported from tmux input.c, server-client.c, screen-write.c @ 8f25579c
use super::{
    blobs::TspBlobStore,
    surface::{SurfaceId, SurfaceStore},
    wire::{DisplayContract, WireMessage},
};
use crate::{
    ids::{ClientId, PaneId, TimerId},
    model::Server,
};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Renderer {
    #[default]
    Ansi,
    Switching,
    Native,
    Detached,
}
pub struct SwitchState {
    pub requested_epoch: u64,
    pub probing_epoch: Option<u64>,
    pub native: bool,
    pub timer: Option<(TimerId, u64)>,
    pub failed: bool,
    pub surface_revision: Option<(SurfaceId, u64)>,
    pub probe_observed: bool,
}
#[derive(Clone, Debug)]
pub struct DrawDebt {
    pub revision: u64,
    pub sequence: u64,
}
pub type DeferredUi = Box<dyn FnOnce(&mut Server)>;
pub struct PaneTspState {
    pub epoch: u64,
    pub generation: u64,
    pub registered: bool,
    /// The program's hello lacks the broker feature (released omp): it
    /// negotiates once and never answers `rmux-view`, so rmux keeps its
    /// renderer and acks its frames while no viewer draws them.
    pub stock: bool,
    pub renderer: Renderer,
    pub contract: Option<DisplayContract>,
    pub leader: Option<ClientId>,
    /// Device pixels per cell of the viewer driving a native overlay.
    pub overlay_pixels: Option<(u32, u32)>,
    pub switch: Option<SwitchState>,
    pub surfaces: SurfaceStore,
    pub blobs: TspBlobStore,
    pub debts: BTreeMap<SurfaceId, VecDeque<DrawDebt>>,
    pub program_hello: serde_json::Value,
    pub replay_failed: bool,
    pub held: VecDeque<(Option<ClientId>, Vec<u8>)>,
    pub held_bytes: usize,
    pub next_anchor: u64,
    pub chunk: Option<super::transport::ChunkSequence>,
    pub chunk_timer: Option<(TimerId, u64)>,
    pub answers_enabled: bool,
    pub program_exited: bool,
    pub pending_input_bytes: usize,
    pub ui_pending: bool,
    pub deferred_ui: Vec<DeferredUi>,
    pub deferred_input: Vec<DeferredUi>,
    pub reported_view: Option<serde_json::Value>,
    pub reported_theme: Option<bool>,
    pub reported_motion: Option<bool>,
    /// Cell views draw the `native_only` note over this pane.
    pub native_note: bool,
    /// The pty's foreground process group when the program said hello.
    pub program_pgrp: Option<rmux_sys::ProcessId>,
}
impl Default for PaneTspState {
    fn default() -> Self {
        Self {
            epoch: 1,
            generation: 1,
            registered: false,
            stock: false,
            renderer: Renderer::Ansi,
            contract: None,
            leader: None,
            overlay_pixels: None,
            switch: None,
            surfaces: SurfaceStore::new(),
            blobs: TspBlobStore::new(),
            debts: BTreeMap::new(),
            program_hello: serde_json::Value::Null,
            replay_failed: false,
            held: VecDeque::new(),
            held_bytes: 0,
            pending_input_bytes: 0,
            next_anchor: 0,
            chunk: None,
            chunk_timer: None,
            answers_enabled: false,
            program_exited: false,
            ui_pending: false,
            deferred_ui: Vec::new(),
            deferred_input: Vec::new(),
            reported_view: None,
            reported_theme: None,
            reported_motion: None,
            native_note: false,
            program_pgrp: None,
        }
    }
}
impl PaneTspState {
    pub fn format(&self) -> &'static str {
        match self.renderer {
            Renderer::Ansi => "ansi",
            Renderer::Switching => "switching",
            Renderer::Native => "native",
            Renderer::Detached => "detached",
        }
    }
}
pub fn now_ms() -> u64 {
    let n = rmux_util::time::Timestamp::now();
    (n.sec as u64).saturating_mul(1000) + (n.usec as u64) / 1000
}
pub fn reply(server: &mut Server, pane: PaneId, message: WireMessage) {
    let _ = crate::model::pane_input::queue_reply(server, pane, message.encode(), true, now_ms());
}
pub fn event(server: &mut Server, pane: PaneId, value: &serde_json::Value) {
    reply(server, pane, WireMessage::json(b'e', value));
}
/// A stock program draws only its native view, so its pane grid stays empty;
/// cell views of the pane show this name over it.
pub fn native_only(server: &Server, pane: PaneId) -> Option<String> {
    let p = server.panes.get(pane)?;
    let state = p.tsp.as_ref()?;
    if !p.modes.is_empty()
        || p.prompt.is_some()
        || !matches!(state.renderer, Renderer::Native | Renderer::Detached)
    {
        return None;
    }
    let title = state.surfaces.selected()?.open.get("title");
    Some(
        title
            .and_then(serde_json::Value::as_str)
            .unwrap_or("This program")
            .to_owned(),
    )
}
/// The program that said hello is no longer the pty's foreground group: it
/// exited or stopped without closing its surfaces (a SIGINT, a crash), and
/// the shell is back. Tern learns this from a shell prompt mark, which a shell
/// inside rmux usually does not send.
pub fn program_left(server: &Server, pane: PaneId) -> bool {
    let Some(p) = server.panes.get(pane) else {
        return false;
    };
    let Some(pgrp) = p
        .tsp
        .as_ref()
        .filter(|s| s.registered)
        .and_then(|s| s.program_pgrp)
    else {
        return false;
    };
    p.fd.as_ref()
        .and_then(|fd| rmux_sys::pty::tcgetpgrp(std::os::fd::AsFd::as_fd(fd)))
        .is_some_and(|now| now != pgrp)
}
pub use super::client_runtime::{
    client_activity, client_message, client_protocol_fault, client_sentinel, client_sync,
    probe_client,
};
pub use super::contract::{recompute, viewers};
pub use super::input::{
    client_read_bound, defer_cell_ui, hold_bytes, native_client, native_pane_client,
    pane_cell_ready, release_input,
};
pub use super::lifetime::{
    drain_anchors, pane_alternate, pane_exited, pane_prompt, pane_reset, pane_respawn,
};
pub use super::pane_message::pane_message;
pub use super::project::{
    close_hidden, close_projection, drop_hidden, hide_projection, project_pending, restore_grid,
};
pub fn refresh_client(server: &mut Server, client: ClientId) {
    close_projection(server, client);
    super::client_runtime::probe_client(server, client);
    super::contract::refresh(server, client);
}
