// SPDX-License-Identifier: GPL-3.0-only

//! GPUs that can wait at the start. One without a screen may take a second to wake, and the
//! built-in panel would stay dark for it.

use super::{device::init_egl, udev_event};
use crate::state::State;

use anyhow::{Context, Result};
use smithay::{
    backend::{
        allocator::gbm::GbmDevice,
        drm::{DrmDeviceFd, DrmNode, NodeType},
        udev::UdevEvent,
    },
    reexports::{
        calloop::{LoopHandle, channel},
        rustix::fs::{Mode, OFlags, open},
    },
    utils::DeviceFd,
};
use tracing::{debug, warn};

use std::path::{Path, PathBuf};

/// A GPU as udev lists it.
pub type Gpu = (libc::dev_t, PathBuf);

/// Splits off the GPUs that no screen needs, as long as another one has the built-in panel:
/// that one renders, whatever the rest turn out to be.
pub fn split(gpus: Vec<Gpu>) -> (Vec<Gpu>, Vec<Gpu>) {
    let screens = gpus
        .iter()
        .map(|(dev, _)| {
            let (major, minor) = (libc::major(*dev), libc::minor(*dev));
            screens(Path::new(&format!("/sys/dev/char/{major}:{minor}")))
        })
        .collect::<Vec<_>>();
    let mut wait = can_wait(&screens).into_iter();
    let (later, now) = gpus.into_iter().partition(|_| wait.next() == Some(true));
    (now, later)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screens {
    BuiltIn,
    Some,
    None,
}

fn can_wait(gpus: &[Screens]) -> Vec<bool> {
    let panel = gpus.contains(&Screens::BuiltIn);
    gpus.iter()
        .map(|screens| panel && *screens == Screens::None)
        .collect()
}

/// What the kernel last saw on a GPU's connectors; reading it wakes nothing. A connector nobody
/// looked at yet, or a GPU without connectors to read, counts as a screen.
fn screens(gpu: &Path) -> Screens {
    let connectors = (gpu.read_dir().into_iter().flatten().flatten())
        .filter_map(|entry| {
            let status = std::fs::read_to_string(entry.path().join("status")).ok()?;
            Some((entry.file_name().into_string().ok()?, status))
        })
        .collect::<Vec<_>>();
    let built_in = |name: &str| {
        ["-eDP-", "-LVDS-", "-DSI-"]
            .iter()
            .any(|i| name.contains(i))
    };
    if (connectors.iter()).any(|(name, status)| status.trim() == "connected" && built_in(name)) {
        Screens::BuiltIn
    } else if !connectors.is_empty() && connectors.iter().all(|(_, s)| s.trim() == "disconnected") {
        Screens::None
    } else {
        Screens::Some
    }
}

/// Adds `gpus` as if they had just been plugged in, each once it is awake. A thread wakes them:
/// the event loop would stand still meanwhile.
pub fn add(gpus: Vec<Gpu>, evlh: &LoopHandle<'static, State>) -> Result<()> {
    if gpus.is_empty() {
        return Ok(());
    }
    let (tx, rx) = channel::channel::<(Gpu, Option<DrmDeviceFd>)>();
    evlh.insert_source(rx, |event, _, state| {
        // Holding `_awake` keeps the GPU from going back to sleep before it is opened.
        let channel::Event::Msg(((dev, path), _awake)) = event else {
            return;
        };
        let known = DrmNode::from_dev_id(dev)
            .is_ok_and(|node| state.backend.kms().drm_devices.contains_key(&node));
        if !known {
            debug!(
                "Adding {}, which had no screen at the start",
                path.display()
            );
            udev_event(
                state,
                UdevEvent::Added {
                    device_id: dev,
                    path,
                },
            );
        }
    })
    .map_err(|err| err.error)
    .context("Failed to wait for the other gpus")?;
    std::thread::Builder::new()
        .name("gpu-wake".into())
        .spawn(move || {
            for (dev, path) in gpus {
                let awake = wake(dev)
                    .inspect_err(|err| warn!("Failed to wake {}: {err:?}", path.display()))
                    .ok();
                if tx.send(((dev, path), awake)).is_err() {
                    return;
                }
            }
        })
        .context("Failed to start a thread for the other gpus")?;
    Ok(())
}

/// Opens the GPU's render node and its driver once.
fn wake(dev: libc::dev_t) -> Result<DrmDeviceFd> {
    let node = DrmNode::from_dev_id(dev)?
        .node_with_type(NodeType::Render)
        .context("No render node")??;
    let path = node.dev_path().context("No path for the render node")?;
    let fd = open(&path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));
    init_egl(&GbmDevice::new(fd.clone())?)?;
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, connectors: &[(&str, &str)]) -> Screens {
        let dir = std::env::temp_dir().join(format!("later-gpus-{}-{name}", std::process::id()));
        std::fs::create_dir_all(dir.join("power")).unwrap();
        for (connector, status) in connectors {
            let connector = dir.join(connector);
            std::fs::create_dir_all(&connector).unwrap();
            std::fs::write(connector.join("status"), format!("{status}\n")).unwrap();
        }
        let screens = screens(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        screens
    }

    #[test]
    fn only_a_gpu_without_a_screen_waits_and_only_for_the_built_in_panel() {
        let panel = gpu(
            "panel",
            &[("card1-eDP-1", "connected"), ("card1-DP-1", "disconnected")],
        );
        let closed = gpu("closed", &[("card1-eDP-1", "disconnected")]);
        let monitor = gpu("monitor", &[("card2-HDMI-A-1", "connected")]);
        let bare = gpu(
            "bare",
            &[
                ("card2-DP-1", "disconnected"),
                ("card2-DP-2", "disconnected"),
            ],
        );
        let unread = gpu(
            "unread",
            &[("card2-DP-1", "disconnected"), ("card2-DP-2", "unknown")],
        );
        let render_only = gpu("render-only", &[]);

        assert_eq!(can_wait(&[bare, panel]), [true, false]);
        assert_eq!(can_wait(&[panel, monitor]), [false, false]);
        assert_eq!(can_wait(&[panel, unread]), [false, false]);
        assert_eq!(can_wait(&[panel, render_only]), [false, false]);
        // Without the panel, any GPU may be the one to render on.
        assert_eq!(can_wait(&[monitor, bare]), [false, false]);
        assert_eq!(can_wait(&[closed, bare]), [false, false]);
    }
}
