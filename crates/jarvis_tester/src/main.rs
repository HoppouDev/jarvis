//! A desktop window for trying Jarvis by typing instead of speaking: the
//! `jarvis_panel` widget, connected to the running VRChat through poibox's OSC
//! connection.

use std::sync::Arc;

use jarvis::{BoxFuture, Osc, OscValue};
use jarvis_panel::JarvisPanel;
use poibox_osc::{Chatbox, Value};

/// poibox's VRChat connection. A wrapper, as neither the trait nor the type is ours.
struct PoiboxOsc(Chatbox);

impl Osc for PoiboxOsc {
	fn query<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, String>> {
		Box::pin(self.0.query(path))
	}

	fn send<'a>(&'a self, address: &'a str, value: OscValue) -> BoxFuture<'a, Result<(), String>> {
		let value = match value {
			OscValue::Bool(b) => Value::Bool(b),
			OscValue::Int(i) => Value::Int(i),
			OscValue::Float(f) => Value::Float(f),
			OscValue::Text(s) => Value::Text(s),
		};
		Box::pin(self.0.send(address, value))
	}
}

/// The window: the panel, and SteamVR's connection kept open while it runs.
struct Tester {
	panel: JarvisPanel,
	_steamvr: Option<openvr::Context>,
}

impl eframe::App for Tester {
	fn ui(&mut self, ui: &mut eframe::egui::Ui, _frame: &mut eframe::Frame) {
		self.panel.ui(ui);
	}
}

fn main() -> eframe::Result {
	eframe::run_native(
		"Jarvis",
		eframe::NativeOptions {
			viewport: eframe::egui::ViewportBuilder::default()
				.with_inner_size([1040.0, 720.0])
				.with_min_inner_size([720.0, 480.0]),
			..Default::default()
		},
		Box::new(|cc| {
			// The panel's icons are SVGs and its screenshots JPEGs.
			egui_extras::install_image_loaders(&cc.egui_ctx);
			jarvis_panel::theme::apply(&cc.egui_ctx);
			let osc: Arc<dyn Osc> = Arc::new(PoiboxOsc(Chatbox::new()));
			// As poibox does: a background SteamVR connection when SteamVR runs (it
			// never starts SteamVR), which Jarvis's screenshots use.
			// SAFETY: one connection, kept for the window's lifetime.
			let steamvr = unsafe { openvr::init(openvr::ApplicationType::Background) }.ok();
			Ok(Box::new(Tester {
				panel: JarvisPanel::new(&cc.egui_ctx, Some(osc)),
				_steamvr: steamvr,
			}))
		}),
	)
}
