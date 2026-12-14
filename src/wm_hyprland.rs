use anyhow::{Context, Result};
use hyprland::dispatch::{Dispatch as HyprDispatch, DispatchType};
use hyprland::prelude::*;
use log::{debug, info, warn};
use serde_json::Value;
use std::process::Command;

use crate::DesktopWindow;

/// The subset of a `hyprctl clients -j` entry that we use.
struct Client {
    address: String,
    title: String,
    /// `None` for special workspaces: Hyprland 0.57 omits their `id`.
    workspace_id: Option<i64>,
    at: (i32, i32),
    size: (i32, i32),
}

/// Run `hyprctl <command> -j` and parse its output.
///
/// The `hyprland` crate's `Clients::get` / `Monitors::get` require
/// `workspace.id`, so they fail as soon as any window sits on a special
/// workspace. Reading the JSON ourselves tolerates the missing field.
fn query(command: &str) -> Result<Value> {
    let output = Command::new("hyprctl")
        .args([command, "-j"])
        .output()
        .context("Failed to run hyprctl")?;
    anyhow::ensure!(output.status.success(), "hyprctl {command} failed");
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("Invalid JSON from hyprctl {command}"))
}

fn pair(value: &Value) -> Option<(i32, i32)> {
    Some((value[0].as_i64()? as i32, value[1].as_i64()? as i32))
}

fn parse_client(value: &Value) -> Option<Client> {
    Some(Client {
        address: value["address"].as_str()?.to_owned(),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        workspace_id: value["workspace"]["id"].as_i64(),
        at: pair(&value["at"])?,
        size: pair(&value["size"])?,
    })
}

fn get_clients() -> Result<Vec<Client>> {
    let clients = query("clients")?;
    let clients = clients.as_array().context("Expected a list of clients")?;
    Ok(clients.iter().filter_map(parse_client).collect())
}

/// The monitor geometry that the renderer needs.
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i64,
    pub height: i64,
    pub scale: f64,
    pub focused: bool,
}

fn parse_monitor(value: &Value) -> Option<Monitor> {
    Some(Monitor {
        name: value["name"].as_str()?.to_owned(),
        x: value["x"].as_i64()? as i32,
        y: value["y"].as_i64()? as i32,
        width: value["width"].as_i64()?,
        height: value["height"].as_i64()?,
        scale: value["scale"].as_f64()?,
        focused: value["focused"].as_bool()?,
    })
}

pub fn get_monitors() -> Result<Vec<Monitor>> {
    let monitors = query("monitors")?;
    let monitors = monitors.as_array().context("Expected a list of monitors")?;
    Ok(monitors.iter().filter_map(parse_monitor).collect())
}

/// Return a list of all visible windows on active workspaces.
pub fn get_windows() -> Result<Vec<DesktopWindow>> {
    // Get all clients
    let client_vec = get_clients().context("Failed to get clients from Hyprland")?;

    // Get monitors to determine visible workspaces
    let monitors = query("monitors").context("Failed to get monitors from Hyprland")?;

    // Collect active workspace IDs from all monitors
    let visible_workspace_ids: Vec<i64> = monitors
        .as_array()
        .context("Expected a list of monitors")?
        .iter()
        .filter_map(|m| m["activeWorkspace"]["id"].as_i64())
        .collect();

    debug!("Visible workspace IDs: {:?}", visible_workspace_ids);

    // Filter clients to only those on visible workspaces
    let visible_clients: Vec<&Client> = client_vec
        .iter()
        .filter(|c| {
            c.workspace_id
                .is_some_and(|id| visible_workspace_ids.contains(&id))
        })
        .collect();

    debug!("Found {} visible windows", visible_clients.len());

    // Get the currently focused client
    let active_address = query("activewindow")
        .ok()
        .and_then(|w| w["address"].as_str().map(str::to_owned));

    // Convert to DesktopWindow
    let mut windows = Vec::new();
    for client in visible_clients {
        // Use the address as a unique ID (convert the string representation to a hash)
        let id = compute_client_id(&client.address);

        let window = DesktopWindow {
            id,
            x_window_id: None, // Wayland doesn't use X11 window IDs
            pos: client.at,
            size: client.size,
            is_focused: active_address.as_ref() == Some(&client.address),
        };
        debug!("Found window: {:?}", window);
        windows.push(window);
    }

    Ok(windows)
}

/// Compute the ID hash for a client address (must match get_windows logic).
fn compute_client_id(address: &str) -> i64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    address.hash(&mut hasher);
    hasher.finish() as i64
}

/// Focus the window with the given address.
///
/// Since Hyprland 0.56 the payload of a `dispatch` IPC request is evaluated as
/// Lua (`return hl.dispatch(<payload>)`), so the legacy string form that
/// `DispatchType::FocusWindow` renders (`focuswindow address:0x…`) is a Lua
/// syntax error. `DispatchType::Custom` passes our own payload through verbatim,
/// which lets us send the Lua dispatcher expression instead.
fn focus(address: &str) -> Result<()> {
    let dispatcher = format!("hl.dsp.focus({{ window = 'address:{address}' }})");
    debug!("Dispatching `{dispatcher}`");
    HyprDispatch::call(DispatchType::Custom(&dispatcher, ""))?;
    Ok(())
}

/// Focus a specific window by its ID.
pub fn focus_window(window: &DesktopWindow) -> Result<()> {
    debug!(
        "focus_window called with ID: {}, pos: {:?}",
        window.id, window.pos
    );

    let client_vec = get_clients()?;

    // Debug: print all client IDs
    for c in &client_vec {
        let cid = compute_client_id(&c.address);
        debug!(
            "Client: {} (ws {:?}), ID: {}, match: {}",
            c.title,
            c.workspace_id,
            cid,
            cid == window.id
        );
    }

    // Find the client that matches this window's ID (hash of address)
    let target_client = client_vec
        .iter()
        .find(|c| compute_client_id(&c.address) == window.id)
        .context("Could not find matching client by ID")?;

    info!(
        "Focusing window: {} at ({}, {})",
        target_client.title, window.pos.0, window.pos.1
    );

    focus(&target_client.address).context("Failed to focus window")?;

    Ok(())
}

/// Swap two windows.
#[allow(dead_code)]
pub fn swap_windows(active_window: &DesktopWindow, window: &DesktopWindow) -> Result<()> {
    let client_vec = get_clients()?;

    let _active_client = client_vec
        .iter()
        .find(|c| compute_client_id(&c.address) == active_window.id)
        .context("Could not find active client by ID")?;

    let target_client = client_vec
        .iter()
        .find(|c| compute_client_id(&c.address) == window.id)
        .context("Could not find target client by ID")?;

    info!(
        "Swapping windows at ({}, {}) <-> ({}, {})",
        active_window.pos.0, active_window.pos.1, window.pos.0, window.pos.1
    );

    // TODO: Implement proper window swapping for Hyprland.
    // Hyprland 0.56 exposes `hl.dsp.window.swap({ target = … })`, which swaps the
    // *focused* window with the target; wiring that up needs the active window to
    // be focused first. For now, just focus the target window.
    focus(&target_client.address).context("Failed to focus target window")?;

    warn!("Window swapping not fully implemented for Hyprland yet");

    Ok(())
}
