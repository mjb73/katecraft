//! Startup floor probe: the cheapest possible eframe window, timed the same way
//! as the editor (`KATECRAFT_TRACE=1`).

fn trace(what: &str) {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    eprintln!("{:6.1}ms| {what}", start.elapsed().as_secs_f64() * 1000.0);
}

struct Probe {
    frames: u64,
}

impl eframe::App for Probe {
    fn ui(&mut self, root: &mut eframe::egui::Ui, _frame: &mut eframe::Frame) {
        if self.frames < 3 {
            trace(&format!("frame {} drawn", self.frames));
        }
        self.frames += 1;
        root.label("probe");
    }
}

fn main() -> eframe::Result<()> {
    trace("main entered");
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1440.0, 900.0])
            .with_decorations(false)
            .with_title("probe"),
        renderer: eframe::Renderer::Glow,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "probe",
        options,
        Box::new(|_cc| Ok(Box::new(Probe { frames: 0 }))),
    )
}
