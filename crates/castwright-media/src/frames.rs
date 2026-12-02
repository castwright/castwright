// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where each source's latest frame lives, so the compositor (a separate pipeline) can pick it
//! up without sharing fate with the source: a GStreamer mailbox for pipeline sources, the
//! shared-memory file for browser sources. And the VA display shared by every pipeline, so
//! VA frames cross pipelines without a copy.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use gstreamer as gst;
use gstreamer::prelude::*;

/// A source pipeline's latest frame. Holds one sample; the source overwrites it.
pub type Mailbox = Arc<Mutex<Option<gst::Sample>>>;

/// Where to read one source's frames.
#[derive(Clone)]
pub enum FrameSource {
    Mailbox(Mailbox),
    /// A browser view's shared-memory frame file.
    Shm(PathBuf),
}

/// Source id → where its frames are. Filled as source units are built.
#[derive(Default)]
pub struct FrameRegistry(Mutex<BTreeMap<String, FrameSource>>);

impl FrameRegistry {
    pub fn insert(&self, id: &str, src: FrameSource) {
        self.0.lock().unwrap().insert(id.into(), src);
    }
    pub fn get(&self, id: &str) -> Option<FrameSource> {
        self.0.lock().unwrap().get(id).cloned()
    }
}

const VA_DISPLAY: &str = "gst.va.display.handle";

fn shared_va() -> &'static Mutex<Option<gst::Context>> {
    static CTX: OnceLock<Mutex<Option<gst::Context>>> = OnceLock::new();
    CTX.get_or_init(Default::default)
}

/// Make `pipeline` use (and publish) the process-wide VA display. VA buffers only mean
/// something on the display that made them; sharing one lets a source pipeline's frames go
/// straight into the compositor pipeline.
pub fn share_va_display(pipeline: &gst::Pipeline) {
    if let Some(ctx) = shared_va().lock().unwrap().clone() {
        pipeline.set_context(&ctx);
    }
    let Some(bus) = pipeline.bus() else { return };
    bus.set_sync_handler(|_, msg| {
        match msg.view() {
            gst::MessageView::NeedContext(nc) if nc.context_type() == VA_DISPLAY => {
                if let Some(ctx) = shared_va().lock().unwrap().clone()
                    && let Some(el) = msg.src().and_then(|s| s.downcast_ref::<gst::Element>())
                {
                    el.set_context(&ctx);
                }
            }
            gst::MessageView::HaveContext(hc) if hc.context().context_type() == VA_DISPLAY => {
                let mut shared = shared_va().lock().unwrap();
                if shared.is_none() {
                    *shared = Some(hc.context());
                }
            }
            _ => {}
        }
        gst::BusSyncReply::Pass
    });
}
