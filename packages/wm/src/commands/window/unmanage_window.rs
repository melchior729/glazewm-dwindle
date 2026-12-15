use anyhow::Context;
use wm_common::{WindowState, WmEvent};

use crate::{
  commands::container::{
    detach_container, dwindle, flatten_child_split_containers,
    set_focused_descendant,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window(
  window: WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspace = window.workspace();

  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();

  // Get container to switch focus to after the window has been removed.
  let focus_target = state.focus_target_after_removal(&window.clone());

  detach_container(window.clone().into())?;

  if dwindle::is_dwindle(config) {
    if let Some(workspace) = &workspace {
      dwindle::cleanup_after_removal(workspace, config)?;
    }
  } else {
    // After detaching the container, flatten any redundant split containers.
    // For example, in the layout V[1 H[2]] where container 1 is detached to
    // become V[H[2]], this will then need to be flattened to V[2].
    for ancestor in ancestors.iter().rev() {
      flatten_child_split_containers(ancestor)?;
    }
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  // Reassign focus to suitable target.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();
    state.unmanaged_or_minimized_timestamp =
      Some(std::time::Instant::now());
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    if dwindle::is_dwindle(config) {
      if let Some(workspace) = workspace {
        state
          .pending_sync
          .queue_containers_to_redraw(workspace.tiling_children());
      }
    } else {
      let ancestor_to_redraw = ancestors
        .into_iter()
        .find(|ancestor| !ancestor.is_detached())
        .context("No ancestor to redraw.")?;

      state
        .pending_sync
        .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
    }
  }

  Ok(())
}
