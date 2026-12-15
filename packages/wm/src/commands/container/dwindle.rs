use anyhow::{bail, Context};
use uuid::Uuid;
use wm_common::{DwindleConfig, TilingDirection, TilingLayout, WmEvent};
use wm_platform::{Direction, Point, Rect};

use super::{
  attach_container, detach_container, flatten_split_container,
  set_focused_descendant, tiling_focus_target, wrap_in_split_container,
};
use crate::{
  models::{
    Container, DirectionContainer, SplitContainer, TilingContainer,
    TilingWindow, Workspace,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters, WindowGetters, MIN_TILING_SIZE,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Options controlling how a tiling window is inserted into a Dwindle binary
/// tree.
#[derive(Default)]
pub struct InsertOptions<'a> {
  /// Explicit target tiling window to split (e.g. drag drop or restore
  /// sibling).
  pub override_target: Option<TilingWindow>,

  /// Explicit focal point used for choosing the target window and split side.
  pub override_focal_point: Option<Point>,

  /// Explicit split direction and side override (e.g. `preselect` or
  /// directional move).
  pub override_direction: Option<&'a Direction>,

  /// Explicit restore parameters `(direction, new_first, new_tiling_size)`
  /// when restoring a window beside its saved sibling.
  pub restore_split: Option<(TilingDirection, bool, f32)>,

  /// Whether this insertion is the result of a mouse drag-and-drop operation.
  pub is_drag: bool,
}

/// Returns `true` if the active user config uses Hyprland Dwindle layout.
#[must_use]
pub fn is_dwindle(config: &UserConfig) -> bool {
  config.value.general.tiling_layout == TilingLayout::Dwindle
}

/// Computes the split direction for a rectangle using Hyprland's aspect-ratio
/// rule (`DwindleAlgorithm.cpp:36`): vertical when
/// `height * split_width_multiplier > width`, otherwise horizontal.
#[must_use]
pub fn aspect_direction(
  rect: &Rect,
  split_width_multiplier: f32,
) -> TilingDirection {
  #[allow(clippy::cast_precision_loss)]
  let split_vertical =
    (rect.height() as f32) * split_width_multiplier > (rect.width() as f32);

  if split_vertical {
    TilingDirection::Vertical
  } else {
    TilingDirection::Horizontal
  }
}

/// Computes the squared Euclidean distance from `point` to the nearest point
/// on or inside `rect` (0 when inside). Matches Hyprland's
/// `vecToRectDistanceSquared`.
#[must_use]
pub fn rect_distance_sq(rect: &Rect, point: &Point) -> i64 {
  let dx = if point.x < rect.left {
    i64::from(rect.left) - i64::from(point.x)
  } else if point.x > rect.right {
    i64::from(point.x) - i64::from(rect.right)
  } else {
    0
  };

  let dy = if point.y < rect.top {
    i64::from(rect.top) - i64::from(point.y)
  } else if point.y > rect.bottom {
    i64::from(point.y) - i64::from(rect.bottom)
  } else {
    0
  };

  dx * dx + dy * dy
}

/// Computes a focal point just outside `rect` in `direction`, crossing
/// `inner_gap`. Mirrors Hyprland's `IModeAlgorithm::focalPointForDir`.
#[must_use]
pub fn focal_point_for_dir(
  rect: &Rect,
  direction: &Direction,
  inner_gap: i32,
) -> Point {
  let offset = inner_gap.max(0) + 2;
  let center = rect.center_point();

  match direction {
    Direction::Up => Point {
      x: center.x,
      y: rect.top - offset,
    },
    Direction::Down => Point {
      x: center.x,
      y: rect.bottom + offset,
    },
    Direction::Left => Point {
      x: rect.left - offset,
      y: center.y,
    },
    Direction::Right => Point {
      x: rect.right + offset,
      y: center.y,
    },
  }
}

/// Resolves `(split_direction, new_window_first)` using Hyprland's exact
/// priority chain (`DwindleAlgorithm.cpp:162-229`).
#[must_use]
pub fn resolve_split_placement(
  target_rect: &Rect,
  cursor_pos: Option<&Point>,
  override_direction: Option<&Direction>,
  is_drag: bool,
  has_focal_point: bool,
  cfg: &DwindleConfig,
) -> (TilingDirection, bool) {
  // Priority 1: Explicit direction override.
  if let Some(dir) = override_direction {
    return match dir {
      Direction::Up => (TilingDirection::Vertical, true),
      Direction::Down => (TilingDirection::Vertical, false),
      Direction::Left => (TilingDirection::Horizontal, true),
      Direction::Right => (TilingDirection::Horizontal, false),
    };
  }

  // Priority 2: 4-triangle diagonal quadrant split (`smart_split` or
  // `precise_mouse_move` during mouse drag).
  if cfg.smart_split || (cfg.precise_mouse_move && is_drag) {
    if let Some(point) = cursor_pos {
      let w = i64::from(target_rect.width().max(1));
      let h = i64::from(target_rect.height().max(1));
      let cx = i64::from(target_rect.left) + w / 2;
      let cy = i64::from(target_rect.top) + h / 2;
      let dx = i64::from(point.x) - cx;
      let dy = i64::from(point.y) - cy;

      // Cross-multiplied equivalent of `|dy / dx| < h / w` (avoids div-by-zero).
      if dy.abs() * w < dx.abs() * h {
        return (TilingDirection::Horizontal, dx <= 0);
      }
      return (TilingDirection::Vertical, dy <= 0);
    }
  }

  // Priority 3: Aspect-ratio split axis + `force_split` / cursor-half side.
  let split_dir = aspect_direction(target_rect, cfg.split_width_multiplier);
  let new_first = if cfg.force_split == 0 || has_focal_point || is_drag {
    cursor_pos.is_some_and(|point| match split_dir {
      TilingDirection::Horizontal => {
        point.x < target_rect.left + target_rect.width() / 2
      }
      TilingDirection::Vertical => {
        point.y < target_rect.top + target_rect.height() / 2
      }
    })
  } else {
    cfg.force_split == 1
  };

  (split_dir, new_first)
}

/// Computes `(first_tiling_size, second_tiling_size)` from Hyprland's
/// `default_split_ratio` (`0.1..=1.9`) and `split_bias` (`0` or `1`).
#[must_use]
pub fn initial_child_sizes(
  default_split_ratio: f32,
  split_bias: u8,
  new_first: bool,
) -> (f32, f32) {
  let mut ratio = default_split_ratio.clamp(0.1, 1.9);
  if split_bias == 1 && new_first {
    ratio = 2.0 - ratio;
  }

  let first = (ratio / 2.0).clamp(MIN_TILING_SIZE, 1.0 - MIN_TILING_SIZE);
  (first, 1.0 - first)
}

/// Inserts a detached `TilingWindow` into `workspace` while preserving strict
/// Hyprland Dwindle binary-tree invariants (`<= 2` tiling children per
/// `Workspace` and strictly `2` tiling children per `SplitContainer`).
pub fn insert_window(
  window: &TilingWindow,
  workspace: &Workspace,
  opts: &InsertOptions<'_>,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !window.is_detached() {
    bail!("Cannot dwindle-insert an already attached window.");
  }

  let cfg = &config.value.dwindle;
  let existing_tiling = workspace.tiling_children().collect::<Vec<_>>();

  // Empty workspace: attach directly and reset root direction to workspace
  // aspect ratio.
  if existing_tiling.is_empty() {
    let ws_rect = workspace.to_rect()?;
    workspace.set_tiling_direction(aspect_direction(
      &ws_rect,
      cfg.split_width_multiplier,
    ));

    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      Some(0),
    )?;
    window.set_tiling_size(1.0);
    return Ok(());
  }

  let cursor_pos = opts
    .override_focal_point
    .clone()
    .or_else(|| state.dispatcher.cursor_position().ok());

  let opening_on = select_target_window(
    window,
    workspace,
    opts,
    cursor_pos.as_ref(),
    state,
    cfg,
  )
  .context("Failed to find target tiling window for dwindle split.")?;

  let target_rect = opening_on.to_rect()?;
  let (split_dir, new_first, first_size, second_size) =
    if let Some((ref restore_dir, restore_first, restore_new_size)) =
      opts.restore_split
    {
      let clamped_new =
        restore_new_size.clamp(MIN_TILING_SIZE, 1.0 - MIN_TILING_SIZE);
      let (first_sz, second_sz) = if restore_first {
        (clamped_new, 1.0 - clamped_new)
      } else {
        (1.0 - clamped_new, clamped_new)
      };
      (restore_dir.clone(), restore_first, first_sz, second_sz)
    } else {
      let (dir, new_first) = resolve_split_placement(
        &target_rect,
        cursor_pos.as_ref(),
        opts.override_direction,
        opts.is_drag,
        opts.override_focal_point.is_some(),
        cfg,
      );
      let (first_sz, second_sz) = initial_child_sizes(
        cfg.default_split_ratio,
        cfg.split_bias,
        new_first,
      );
      (dir, new_first, first_sz, second_sz)
    };

  let opening_parent = opening_on.parent().context("Target has no parent.")?;
  let mut skip_recalc_id = None;

  // Subcase A: Workspace currently has a single tiling window; turn the
  // workspace itself into the root binary split (avoids redundant wrapper
  // `SplitContainer` and preserves `single_window_outer_gap`).
  if opening_parent.id() == workspace.id() && existing_tiling.len() == 1 {
    workspace.set_tiling_direction(split_dir);

    let insert_index = if new_first {
      opening_on.index()
    } else {
      opening_on.index() + 1
    };

    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      Some(insert_index),
    )?;

    if new_first {
      window.set_tiling_size(first_size);
      opening_on.set_tiling_size(second_size);
    } else {
      opening_on.set_tiling_size(first_size);
      window.set_tiling_size(second_size);
    }

    if opts.override_direction.is_some() || opts.restore_split.is_some() {
      skip_recalc_id = Some(workspace.id());
    }
  } else {
    // Subcase B: Wrap only `opening_on` in a new binary `SplitContainer` so
    // it shares `opening_on`'s exact slot with `window`.
    let new_split =
      SplitContainer::new(split_dir, config.value.gaps.clone());

    wrap_in_split_container(
      &new_split,
      &opening_parent,
      &[opening_on.clone().into()],
    )?;

    let insert_index = usize::from(!new_first);
    attach_container(
      &window.clone().into(),
      &new_split.clone().into(),
      Some(insert_index),
    )?;

    if new_first {
      window.set_tiling_size(first_size);
      opening_on.set_tiling_size(second_size);
    } else {
      opening_on.set_tiling_size(first_size);
      window.set_tiling_size(second_size);
    }

    if opts.override_direction.is_some() || opts.restore_split.is_some() {
      skip_recalc_id = Some(new_split.id());
    }
  }

  recalculate_workspace_with_skip(workspace, config, skip_recalc_id)?;

  Ok(())
}

/// Cleans up a workspace after a tiling window is detached (closed,
/// minimized, floated, fullscreened, or moved away), preserving binary-tree
/// invariants without flattening 2-child same-direction splits.
pub fn cleanup_after_removal(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cfg = &config.value.dwindle;

  // Iteratively collapse empty or single-child `SplitContainer`s and promote
  // a lone `SplitContainer` child directly into `workspace`.
  loop {
    let mut changed = false;

    // Collect descendant split containers deepest-first so inner collapses
    // happen cleanly before outer checks.
    let mut splits = workspace
      .descendants()
      .filter_map(|c| c.as_split().cloned())
      .collect::<Vec<_>>();
    splits.reverse();

    for split in splits {
      if split.is_detached() {
        continue;
      }

      let tiling_children = split.tiling_children().collect::<Vec<_>>();
      match tiling_children.len() {
        0 => {
          detach_container(split.into())?;
          changed = true;
        }
        1 => {
          tiling_children[0].set_tiling_size(1.0);
          flatten_split_container(split)?;
          changed = true;
        }
        2 => {
          normalize_pair_sizes(&tiling_children[0], &tiling_children[1]);
        }
        _ => {}
      }
    }

    let root_tiling = workspace.tiling_children().collect::<Vec<_>>();
    match root_tiling.len() {
      0 => {
        if let Ok(ws_rect) = workspace.to_rect() {
          workspace.set_tiling_direction(aspect_direction(
            &ws_rect,
            cfg.split_width_multiplier,
          ));
        }
      }
      1 => match &root_tiling[0] {
        TilingContainer::Split(split) => {
          workspace.set_tiling_direction(split.tiling_direction());
          split.set_tiling_size(1.0);
          flatten_split_container(split.clone())?;
          changed = true;
        }
        TilingContainer::TilingWindow(win) => {
          win.set_tiling_size(1.0);
          if let Ok(ws_rect) = workspace.to_rect() {
            workspace.set_tiling_direction(aspect_direction(
              &ws_rect,
              cfg.split_width_multiplier,
            ));
          }
        }
      },
      2 => {
        normalize_pair_sizes(&root_tiling[0], &root_tiling[1]);
      }
      _ => {}
    }

    if !changed {
      break;
    }
  }

  recalculate_workspace(workspace, config)?;

  Ok(())
}

/// Top-down recalculation matching Hyprland's
/// `SDwindleNodeData::recalcSizePosRecursive`.
///
/// When `preserve_split` and `smart_split` are both `false`, re-computes each
/// node's split direction from its live bounding box.
pub fn recalculate_workspace(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<()> {
  recalculate_workspace_with_skip(workspace, config, None)
}

fn recalculate_workspace_with_skip(
  workspace: &Workspace,
  config: &UserConfig,
  skip_id: Option<Uuid>,
) -> anyhow::Result<()> {
  let cfg = &config.value.dwindle;
  if cfg.preserve_split || cfg.smart_split {
    return Ok(());
  }

  recalculate_direction_container(
    &workspace.clone().into(),
    cfg.split_width_multiplier,
    skip_id,
  )
}

fn recalculate_direction_container(
  container: &DirectionContainer,
  split_width_multiplier: f32,
  skip_id: Option<Uuid>,
) -> anyhow::Result<()> {
  let tiling_children = container.tiling_children().collect::<Vec<_>>();
  if tiling_children.len() < 2 {
    return Ok(());
  }

  if skip_id != Some(container.id()) {
    if let Ok(rect) = container.to_rect() {
      container.set_tiling_direction(aspect_direction(
        &rect,
        split_width_multiplier,
      ));
    }
  }

  for child in tiling_children {
    if let TilingContainer::Split(split) = child {
      recalculate_direction_container(
        &split.into(),
        split_width_multiplier,
        skip_id,
      )?;
    }
  }

  Ok(())
}

/// Converts any existing N-ary (>2 tiling children) containers in `workspace`
/// into a valid binary Dwindle tree (used when reloading config into Dwindle
/// mode on a live session).
pub fn normalize_workspace_to_binary(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<()> {
  normalize_container_to_binary(&workspace.clone().into(), config)?;
  cleanup_after_removal(workspace, config)
}

fn normalize_container_to_binary(
  container: &DirectionContainer,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let tiling_children = container.tiling_children().collect::<Vec<_>>();
  if tiling_children.len() > 2 {
    // Wrap children[1..] into a nested binary split so this container holds
    // strictly 2 tiling children, then recurse on the nested split.
    let tail = &tiling_children[1..];
    let container_rect = container.to_rect()?;
    let half_rect = match container.tiling_direction() {
      TilingDirection::Horizontal => Rect::from_xy(
        container_rect.x() + container_rect.width() / 2,
        container_rect.y(),
        container_rect.width() / 2,
        container_rect.height(),
      ),
      TilingDirection::Vertical => Rect::from_xy(
        container_rect.x(),
        container_rect.y() + container_rect.height() / 2,
        container_rect.width(),
        container_rect.height() / 2,
      ),
    };

    let nested_dir = aspect_direction(
      &half_rect,
      config.value.dwindle.split_width_multiplier,
    );
    let nested_split =
      SplitContainer::new(nested_dir, config.value.gaps.clone());

    wrap_in_split_container(&nested_split, &container.clone().into(), tail)?;
    tiling_children[0].set_tiling_size(0.5);
    nested_split.set_tiling_size(0.5);

    normalize_container_to_binary(&nested_split.into(), config)?;
  }

  for child in container.tiling_children() {
    if let TilingContainer::Split(split) = child {
      normalize_container_to_binary(&split.into(), config)?;
    }
  }

  Ok(())
}

/// Flips the split orientation of `container`'s immediate parent (stacked <->
/// side-by-side) in place without flattening. Mirrors Hyprland's
/// `CDwindleAlgorithm::toggleSplit`.
pub fn toggle_split(
  container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let target_parent = match container {
    Container::TilingWindow(_) | Container::Split(_) => container
      .parent()
      .and_then(|parent| parent.as_direction_container().ok()),
    Container::Workspace(ws) => Some(ws.clone().into()),
    _ => None,
  };

  let Some(parent) = target_parent else {
    return Ok(());
  };

  if parent.tiling_children().count() < 2 {
    return Ok(());
  }

  parent.set_tiling_direction(parent.tiling_direction().inverse());

  state
    .pending_sync
    .queue_containers_to_redraw(parent.tiling_children());

  state.emit_event(WmEvent::TilingDirectionChanged {
    direction_container: parent.to_dto()?,
    new_tiling_direction: parent.tiling_direction(),
  });

  Ok(())
}

/// Swaps the two tiling children of `container`'s immediate parent split in
/// place. Mirrors Hyprland's `CDwindleAlgorithm::swapSplit`.
pub fn swap_split(
  container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let target_parent = match container {
    Container::TilingWindow(_) | Container::Split(_) => container
      .parent()
      .and_then(|parent| parent.as_direction_container().ok()),
    Container::Workspace(ws) => Some(ws.clone().into()),
    _ => None,
  };

  let Some(parent) = target_parent else {
    return Ok(());
  };

  let tiling_children = parent.tiling_children().collect::<Vec<_>>();
  if tiling_children.len() < 2 {
    return Ok(());
  }

  swap_sibling_tiling_containers(&parent, &tiling_children[0], &tiling_children[1]);

  state
    .pending_sync
    .queue_containers_to_redraw(parent.tiling_children());

  Ok(())
}

/// Swaps `window` in place with the adjacent tiling window in `direction`
/// (within the same workspace or across monitors). Mirrors Hyprland's
/// `swapwindow` / `CDwindleAlgorithm::swapTargets` (Omarchy `Super+Shift+Arrow`).
pub fn swap_window_in_direction(
  window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let origin_container: Container = window.clone().into();
  let origin_workspace = window.workspace().context("No workspace.")?;

  // First look for an adjacent tiling window in the same workspace using the
  // exact same directional resolution as `focus --direction`.
  let local_target = tiling_focus_target(&origin_container, direction)?
    .and_then(|c| c.as_tiling_window().cloned());

  if let Some(target_window) = local_target {
    swap_tiling_windows(window, &target_window, state)?;
    return Ok(());
  }

  // Otherwise check for an adjacent monitor in `direction`.
  let origin_monitor = window.monitor().context("No monitor.")?;
  let Some(target_workspace) = state
    .monitor_in_direction(&origin_monitor, direction)?
    .and_then(|monitor| monitor.displayed_workspace())
  else {
    return Ok(());
  };

  let cross_target =
    target_workspace.descendant_in_direction(&direction.inverse());

  if let Some(target_window) = cross_target {
    swap_tiling_windows(window, &target_window, state)?;
  } else {
    // Adjacent monitor workspace has no tiling windows yet: transfer window
    // into it cleanly.
    transfer_window_to_workspace(
      window,
      &origin_workspace,
      &target_workspace,
      None,
      state,
      config,
    )?;
  }

  Ok(())
}

/// Moves `window` in `direction` using Hyprland's
/// `CDwindleAlgorithm::moveTargetInDirection` (`focalPointForDir` + detach +
/// re-insert), preserving strict binary tree invariants and never inverting
/// the workspace root.
pub fn move_window_in_direction(
  window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspace = window.workspace().context("No workspace.")?;
  let monitor = window.monitor().context("No monitor.")?;
  let win_rect = window.to_rect()?;
  let (h_gap, v_gap) = window.inner_gaps()?;
  let gap = match direction {
    Direction::Left | Direction::Right => h_gap,
    Direction::Up | Direction::Down => v_gap,
  };

  let focal_point = focal_point_for_dir(&win_rect, direction, gap);

  // Check if the focal point lands on another monitor (or crosses the edge
  // toward another monitor).
  let target_monitor = state
    .monitor_at_point(&focal_point)
    .filter(|m| m.id() != monitor.id())
    .or_else(|| {
      let ws_rect = workspace.to_rect().ok()?;
      let crossed_edge = match direction {
        Direction::Up => focal_point.y < ws_rect.top,
        Direction::Down => focal_point.y > ws_rect.bottom,
        Direction::Left => focal_point.x < ws_rect.left,
        Direction::Right => focal_point.x > ws_rect.right,
      };
      if crossed_edge {
        state.monitor_in_direction(&monitor, direction).ok().flatten()
      } else {
        None
      }
    });

  if let Some(target_monitor) = target_monitor {
    if let Some(target_workspace) = target_monitor.displayed_workspace() {
      transfer_window_to_workspace(
        window,
        &workspace,
        &target_workspace,
        Some(focal_point),
        state,
        config,
      )?;
    }
    return Ok(());
  }

  // Only one tiling window on this workspace and no monitor in `direction`.
  let total_tiling_windows = workspace
    .descendants()
    .filter(Container::is_tiling_window)
    .count();
  if total_tiling_windows <= 1 {
    return Ok(());
  }

  // Hyprland `DwindleAlgorithm.cpp:577-588`: if moving directly across our
  // immediate split divider toward a single-window partner, simply swap
  // positions with that partner.
  if let Some(parent) = window
    .parent()
    .and_then(|p| p.as_direction_container().ok())
  {
    let tiling_children = parent.tiling_children().collect::<Vec<_>>();
    if tiling_children.len() == 2
      && parent.tiling_direction() == TilingDirection::from_direction(direction)
    {
      let moving_to_second =
        matches!(direction, Direction::Down | Direction::Right)
          && tiling_children[0].id() == window.id()
          && tiling_children[1].is_tiling_window();
      let moving_to_first =
        matches!(direction, Direction::Up | Direction::Left)
          && tiling_children[1].id() == window.id()
          && tiling_children[0].is_tiling_window();

      if moving_to_second || moving_to_first {
        swap_sibling_tiling_containers(
          &parent,
          &tiling_children[0],
          &tiling_children[1],
        );
        state
          .pending_sync
          .queue_containers_to_redraw(parent.tiling_children())
          .queue_cursor_jump();

        if window.has_focus(None) {
          state.emit_event(WmEvent::FocusedContainerMoved {
            focused_container: window.to_dto()?,
          });
        }
        return Ok(());
      }
    }
  }

  // Detach from current tree slot, collapse parent, and re-insert at
  // `focal_point`.
  let was_focused = window.has_focus(None);
  detach_container(window.clone().into())?;
  cleanup_after_removal(&workspace, config)?;

  insert_window(
    window,
    &workspace,
    &InsertOptions {
      override_focal_point: Some(focal_point),
      ..InsertOptions::default()
    },
    state,
    config,
  )?;

  if was_focused {
    set_focused_descendant(&window.clone().into(), None);
    state.emit_event(WmEvent::FocusedContainerMoved {
      focused_container: window.to_dto()?,
    });
  }

  state
    .pending_sync
    .queue_containers_to_redraw(workspace.tiling_children())
    .queue_cursor_jump();

  Ok(())
}

/// Finds the tiling window inside `workspace` closest to `point`, optionally
/// excluding `skip_id`.
#[must_use]
pub fn closest_tiling_window(
  workspace: &Workspace,
  point: &Point,
  skip_id: Option<Uuid>,
) -> Option<TilingWindow> {
  let mut best: Option<(TilingWindow, i64)> = None;

  for desc in workspace.descendants() {
    let Some(win) = desc.as_tiling_window() else {
      continue;
    };
    if skip_id == Some(win.id()) {
      continue;
    }
    let Ok(rect) = win.to_rect() else {
      continue;
    };
    let dist = rect_distance_sq(&rect, point);
    if best.as_ref().is_none_or(|(_, best_dist)| dist < *best_dist) {
      best = Some((win.clone(), dist));
    }
  }

  best.map(|(win, _)| win)
}

/// Chooses the existing `TilingWindow` to split when inserting `new_window`
/// into `workspace`. Mirrors Hyprland `DwindleAlgorithm.cpp:88-127`.
fn select_target_window(
  new_window: &TilingWindow,
  workspace: &Workspace,
  opts: &InsertOptions<'_>,
  cursor_pos: Option<&Point>,
  state: &WmState,
  cfg: &DwindleConfig,
) -> Option<TilingWindow> {
  if let Some(target) = &opts.override_target {
    if target.id() != new_window.id()
      && target.workspace().is_some_and(|ws| ws.id() == workspace.id())
    {
      return Some(target.clone());
    }
  }

  if let Some(ref focal) = opts.override_focal_point {
    if let Some(closest) =
      closest_tiling_window(workspace, focal, Some(new_window.id()))
    {
      return Some(closest);
    }
  }

  if !cfg.use_active_for_splits && workspace.is_displayed() {
    if let Some(cursor) = cursor_pos {
      if let Some(under_cursor) =
        closest_tiling_window(workspace, cursor, Some(new_window.id()))
      {
        return Some(under_cursor);
      }
    }
  }

  // Active focused tiling window on the target workspace.
  if let Some(Container::TilingWindow(focused)) = state.focused_container()
  {
    if focused.id() != new_window.id()
      && focused.workspace().is_some_and(|ws| ws.id() == workspace.id())
    {
      return Some(focused);
    }
  }

  // Fallback: most recently focused tiling window on `workspace`.
  workspace
    .descendant_focus_order()
    .filter_map(|c| c.as_tiling_window().cloned())
    .find(|w| w.id() != new_window.id())
    .or_else(|| {
      workspace
        .descendants()
        .filter_map(|c| c.as_tiling_window().cloned())
        .find(|w| w.id() != new_window.id())
    })
}

/// Swaps two `TilingWindow`s directly in place (same parent, different
/// parents, or across workspaces/monitors) while preserving split ratios and
/// tree structure.
fn swap_tiling_windows(
  win_a: &TilingWindow,
  win_b: &TilingWindow,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if win_a.id() == win_b.id() {
    return Ok(());
  }

  let parent_a = win_a.parent().context("No parent for window A.")?;
  let parent_b = win_b.parent().context("No parent for window B.")?;
  let ws_a = win_a.workspace().context("No workspace for window A.")?;
  let ws_b = win_b.workspace().context("No workspace for window B.")?;
  let mon_a = win_a.monitor().context("No monitor for window A.")?;
  let mon_b = win_b.monitor().context("No monitor for window B.")?;

  let was_a_focused = win_a.has_focus(None);

  if parent_a.id() == parent_b.id() {
    let dir_parent = parent_a
      .as_direction_container()
      .context("Parent is not a direction container.")?;
    swap_sibling_tiling_containers(
      &dir_parent,
      &win_a.clone().into(),
      &win_b.clone().into(),
    );
  } else {
    let idx_a = win_a.index();
    let idx_b = win_b.index();
    let size_a = win_a.tiling_size();
    let size_b = win_b.tiling_size();

    // Swap child slots in both parents.
    parent_a.borrow_children_mut()[idx_a] = win_b.clone().into();
    parent_b.borrow_children_mut()[idx_b] = win_a.clone().into();

    // Swap parent pointers.
    *win_a.borrow_parent_mut() = Some(parent_b.clone());
    *win_b.borrow_parent_mut() = Some(parent_a.clone());

    // Update focus order IDs in both parents.
    for id in parent_a.borrow_child_focus_order_mut().iter_mut() {
      if *id == win_a.id() {
        *id = win_b.id();
        break;
      }
    }
    for id in parent_b.borrow_child_focus_order_mut().iter_mut() {
      if *id == win_b.id() {
        *id = win_a.id();
        break;
      }
    }

    // Swap tiling sizes so each visual slot keeps its exact geometry.
    win_a.set_tiling_size(size_b);
    win_b.set_tiling_size(size_a);

    // Handle cross-monitor DPI and floating placement updates.
    if mon_a.id() != mon_b.id() {
      if mon_a.has_dpi_difference(&ws_b.clone().into())? {
        win_a.set_has_pending_dpi_adjustment(true);
        win_b.set_has_pending_dpi_adjustment(true);
      }

      win_a.set_floating_placement(
        win_a
          .floating_placement()
          .translate_to_center(&ws_b.to_rect()?),
      );
      win_b.set_floating_placement(
        win_b
          .floating_placement()
          .translate_to_center(&ws_a.to_rect()?),
      );
    }
  }

  if was_a_focused {
    set_focused_descendant(&win_a.clone().into(), None);
    state.emit_event(WmEvent::FocusedContainerMoved {
      focused_container: win_a.to_dto()?,
    });
  }

  state
    .pending_sync
    .queue_container_to_redraw(win_a.clone())
    .queue_container_to_redraw(win_b.clone())
    .queue_cursor_jump();

  if ws_a.id() != ws_b.id() {
    state
      .pending_sync
      .queue_workspace_to_reorder(ws_a)
      .queue_workspace_to_reorder(ws_b);
  }

  Ok(())
}

/// Transfers `window` from `origin_workspace` to `target_workspace` in Dwindle
/// mode, collapsing the origin tree and binary-inserting into the target.
fn transfer_window_to_workspace(
  window: &TilingWindow,
  origin_workspace: &Workspace,
  target_workspace: &Workspace,
  focal_point: Option<Point>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let origin_monitor = origin_workspace.monitor().context("No monitor.")?;
  let target_monitor = target_workspace.monitor().context("No monitor.")?;

  if origin_monitor.has_dpi_difference(&target_workspace.clone().into())? {
    window.set_has_pending_dpi_adjustment(true);
  }

  if origin_monitor.id() != target_monitor.id() {
    window.set_floating_placement(
      window
        .floating_placement()
        .translate_to_center(&target_workspace.to_rect()?),
    );
  }

  let focus_target =
    state.focus_target_after_removal(&window.clone().into());
  let was_focused = window.has_focus(None);

  detach_container(window.clone().into())?;
  cleanup_after_removal(origin_workspace, config)?;

  if let Some(focus_target) = focus_target {
    set_focused_descendant(
      &focus_target,
      Some(&origin_workspace.clone().into()),
    );
  }

  insert_window(
    window,
    target_workspace,
    &InsertOptions {
      override_focal_point: focal_point,
      ..InsertOptions::default()
    },
    state,
    config,
  )?;

  if was_focused {
    set_focused_descendant(&window.clone().into(), None);
    state.emit_event(WmEvent::FocusedContainerMoved {
      focused_container: window.to_dto()?,
    });
  }

  state
    .pending_sync
    .queue_containers_to_redraw(origin_workspace.tiling_children())
    .queue_containers_to_redraw(target_workspace.tiling_children())
    .queue_cursor_jump()
    .queue_workspace_to_reorder(target_workspace.clone());

  Ok(())
}

/// Swaps two direct tiling children inside `parent` while keeping each slot's
/// `tiling_size` ratio fixed (matching Hyprland's `std::swap(children[0],
/// children[1])`).
fn swap_sibling_tiling_containers(
  parent: &DirectionContainer,
  a: &TilingContainer,
  b: &TilingContainer,
) {
  let idx_a = a.index();
  let idx_b = b.index();
  parent.borrow_children_mut().swap(idx_a, idx_b);

  let size_a = a.tiling_size();
  let size_b = b.tiling_size();
  a.set_tiling_size(size_b);
  b.set_tiling_size(size_a);
}

/// Normalizes two sibling tiling sizes so they sum to `1.0` and stay within
/// valid bounds.
fn normalize_pair_sizes(a: &TilingContainer, b: &TilingContainer) {
  let sum = a.tiling_size() + b.tiling_size();
  if sum <= 0.0 {
    a.set_tiling_size(0.5);
    b.set_tiling_size(0.5);
  } else if (sum - 1.0).abs() > 1e-4 {
    let first = (a.tiling_size() / sum).clamp(MIN_TILING_SIZE, 1.0 - MIN_TILING_SIZE);
    a.set_tiling_size(first);
    b.set_tiling_size(1.0 - first);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn aspect_direction_respects_multiplier() {
    let landscape = Rect::from_xy(0, 0, 3824, 2208);
    assert_eq!(aspect_direction(&landscape, 1.0), TilingDirection::Horizontal);
    // With high multiplier (2.0): 2208 * 2.0 > 3824 -> Vertical.
    assert_eq!(aspect_direction(&landscape, 2.0), TilingDirection::Vertical);

    let portrait = Rect::from_xy(0, 0, 1908, 2208);
    assert_eq!(aspect_direction(&portrait, 1.0), TilingDirection::Vertical);
    assert_eq!(aspect_direction(&portrait, 0.8), TilingDirection::Horizontal);

    let square = Rect::from_xy(0, 0, 1000, 1000);
    assert_eq!(aspect_direction(&square, 1.0), TilingDirection::Horizontal);
  }

  #[test]
  fn rect_distance_sq_inside_and_outside() {
    let r = Rect::from_xy(100, 200, 400, 300); // 100..500, 200..500
    assert_eq!(rect_distance_sq(&r, &Point { x: 250, y: 350 }), 0);
    assert_eq!(rect_distance_sq(&r, &Point { x: 100, y: 200 }), 0);
    assert_eq!(rect_distance_sq(&r, &Point { x: 90, y: 350 }), 100);
    assert_eq!(rect_distance_sq(&r, &Point { x: 503, y: 504 }), 25);
  }

  #[test]
  fn smart_split_four_quadrants() {
    let r = Rect::from_xy(0, 0, 1000, 500);
    let cfg = DwindleConfig {
      smart_split: true,
      ..DwindleConfig::default()
    };

    // Right triangle
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 900, y: 250 }), None, false, false, &cfg),
      (TilingDirection::Horizontal, false)
    );
    // Left triangle
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 100, y: 250 }), None, false, false, &cfg),
      (TilingDirection::Horizontal, true)
    );
    // Top triangle
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 500, y: 50 }), None, false, false, &cfg),
      (TilingDirection::Vertical, true)
    );
    // Bottom triangle
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 500, y: 450 }), None, false, false, &cfg),
      (TilingDirection::Vertical, false)
    );
    // Exact center (dx == 0, dy == 0): must not panic / divide by zero.
    let _ = resolve_split_placement(&r, Some(&Point { x: 500, y: 250 }), None, false, false, &cfg);
  }

  #[test]
  fn force_split_modes() {
    let r = Rect::from_xy(0, 0, 1920, 1080);

    // Omarchy default: force_split = 2 -> always right/bottom (new_first = false)
    let omarchy = DwindleConfig {
      force_split: 2,
      ..DwindleConfig::default()
    };
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 100, y: 100 }), None, false, false, &omarchy),
      (TilingDirection::Horizontal, false)
    );

    // force_split = 1 -> always left/top (new_first = true)
    let left_top = DwindleConfig {
      force_split: 1,
      ..DwindleConfig::default()
    };
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 1800, y: 900 }), None, false, false, &left_top),
      (TilingDirection::Horizontal, true)
    );

    // force_split = 0 -> follows mouse half
    let follow = DwindleConfig {
      force_split: 0,
      ..DwindleConfig::default()
    };
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 100, y: 500 }), None, false, false, &follow),
      (TilingDirection::Horizontal, true)
    );
    assert_eq!(
      resolve_split_placement(&r, Some(&Point { x: 1800, y: 500 }), None, false, false, &follow),
      (TilingDirection::Horizontal, false)
    );
  }

  #[test]
  fn split_ratio_and_bias() {
    let (a, b) = initial_child_sizes(1.0, 0, false);
    assert!((a - 0.5).abs() < 1e-6);
    assert!((b - 0.5).abs() < 1e-6);

    // split_bias = 0: first child always gets ratio / 2 = 0.6.
    let (a, b) = initial_child_sizes(1.2, 0, true);
    assert!((a - 0.6).abs() < 1e-6);
    assert!((b - 0.4).abs() < 1e-6);

    // split_bias = 1 with new_first = true: existing (second) keeps 0.6,
    // new (first) gets 0.4.
    let (a, b) = initial_child_sizes(1.2, 1, true);
    assert!((a - 0.4).abs() < 1e-6);
    assert!((b - 0.6).abs() < 1e-6);

    // Clamping extremes.
    let (a, b) = initial_child_sizes(5.0, 0, false);
    assert!((a - 0.95).abs() < 1e-6);
    assert!((b - 0.05).abs() < 1e-6);
  }

  #[test]
  fn focal_point_offsets_past_gap() {
    let r = Rect::from_xy(100, 100, 400, 200); // right=500, bottom=300, center=(300, 200)
    let left = focal_point_for_dir(&r, &Direction::Left, 8);
    assert_eq!((left.x, left.y), (90, 200));
    let right = focal_point_for_dir(&r, &Direction::Right, 8);
    assert_eq!((right.x, right.y), (510, 200));
    let up = focal_point_for_dir(&r, &Direction::Up, 8);
    assert_eq!((up.x, up.y), (300, 90));
    let down = focal_point_for_dir(&r, &Direction::Down, 8);
    assert_eq!((down.x, down.y), (300, 310));
  }

  /// Pure structural test verifying Hyprland's golden-spiral geometry across
  /// sequential splits on a 3824x2208 4K workspace.
  #[test]
  fn golden_spiral_sequence_4k() {
    let cfg = DwindleConfig::default(); // Omarchy: force_split = 2, mult = 1.0
    let mut box_rect = Rect::from_xy(8, 88, 3824, 2208);

    // 1 -> 2: 3824x2208 -> Horizontal, new window takes right half (1912x2208).
    let (dir1, first1) = resolve_split_placement(&box_rect, None, None, false, false, &cfg);
    assert_eq!((dir1, first1), (TilingDirection::Horizontal, false));
    box_rect = Rect::from_xy(box_rect.x() + box_rect.width() / 2, box_rect.y(), box_rect.width() / 2, box_rect.height());

    // 2 -> 3: 1912x2208 -> Vertical, new window takes bottom-right (1912x1104).
    let (dir2, first2) = resolve_split_placement(&box_rect, None, None, false, false, &cfg);
    assert_eq!((dir2, first2), (TilingDirection::Vertical, false));
    box_rect = Rect::from_xy(box_rect.x(), box_rect.y() + box_rect.height() / 2, box_rect.width(), box_rect.height() / 2);

    // 3 -> 4: 1912x1104 -> Horizontal, new window takes bottom-right-right (956x1104).
    let (dir3, first3) = resolve_split_placement(&box_rect, None, None, false, false, &cfg);
    assert_eq!((dir3, first3), (TilingDirection::Horizontal, false));
    box_rect = Rect::from_xy(box_rect.x() + box_rect.width() / 2, box_rect.y(), box_rect.width() / 2, box_rect.height());

    // 4 -> 5: 956x1104 -> Vertical.
    let (dir4, first4) = resolve_split_placement(&box_rect, None, None, false, false, &cfg);
    assert_eq!((dir4, first4), (TilingDirection::Vertical, false));
  }
}
