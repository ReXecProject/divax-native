//! DivaX Native — Slint launcher.
//!
//! The GUI owns no decisions: it renders `divax-core` state and forwards user intent. From M8 the
//! recompile window is driven by pipeline events; until then the stage walk is simulated so the
//! flow can be reviewed end to end. The simulation is labelled as such in the log line, never
//! presented as a real build.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use divax_core::display::DisplayInfo;
use divax_core::paths::Paths;
use divax_core::progress::{self, ALL_STAGES};
use divax_core::{ResolutionMode, Settings, resolution};
use slint::{ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

const TICK_MS: u32 = 120;
const STAGE_MS: u32 = 420;
const COUNTDOWN_MS: u32 = 1_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Running,
    Finished,
}

struct Simulation {
    phase: Phase,
    done: usize,
    acc_ms: u32,
    countdown: i32,
}

impl Simulation {
    fn new() -> Self {
        Self {
            phase: Phase::Idle,
            done: 0,
            acc_ms: 0,
            countdown: 3,
        }
    }

    fn start(&mut self) {
        self.phase = Phase::Running;
        self.done = 0;
        self.acc_ms = 0;
        self.countdown = 3;
    }

    fn cancel(&mut self) {
        *self = Self::new();
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = Paths::resolve();
    if let Err(error) = paths.ensure() {
        eprintln!(
            "veri klasörü oluşturulamadı ({}): {error}",
            paths.root.display()
        );
    }

    let display = DisplayInfo::primary_or_fallback();
    let loaded = match Settings::load(&paths.config) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("{error} — varsayılan ayarlar kullanılıyor");
            Settings::default()
        }
    };
    let settings = Rc::new(RefCell::new(loaded));

    let ui = MainWindow::new()?;
    ui.set_stages(ModelRc::new(VecModel::from(stage_titles())));
    ui.set_display_label(format!("Ekran: {}", display.describe()).into());
    ui.set_game_title("Project DIVA X".into());
    ui.set_game_id("PCSB01007".into());
    ui.set_package_status("Paket seçilmedi · .pkg + work.bin".into());
    ui.set_status("Hazır · M0 iskeleti".into());
    ui.set_current_screen(0);
    apply_settings(&ui, &settings.borrow(), &display);

    let sim = Rc::new(RefCell::new(Simulation::new()));

    wire_navigation(&ui);
    wire_settings(&ui, Rc::clone(&settings), display, &paths);
    wire_actions(&ui, Rc::clone(&sim));
    let timer = wire_ticker(&ui, Rc::clone(&sim));

    ui.run()?;
    drop(timer);
    Ok(())
}

fn stage_titles() -> Vec<SharedString> {
    ALL_STAGES
        .iter()
        .map(|stage| SharedString::from(stage.title()))
        .collect()
}

fn apply_settings(ui: &MainWindow, settings: &Settings, display: &DisplayInfo) {
    let graphics = &settings.graphics;
    ui.set_resolution_auto(graphics.resolution == ResolutionMode::Auto);
    let scale = settings.effective_scale(display);
    ui.set_render_scale(scale as f32);
    ui.set_scale_label(format!("{scale}x").into());
    ui.set_resolution_label(resolution::describe(scale).into());
    ui.set_fps(graphics.target_fps as i32);
    ui.set_vsync(graphics.vsync);
    ui.set_shader_precompile(graphics.shader_precompile);
}

fn wire_navigation(ui: &MainWindow) {
    let weak = ui.as_weak();
    ui.on_nav(move |screen| {
        if let Some(ui) = weak.upgrade() {
            ui.set_current_screen(screen.clamp(0, 5));
        }
    });
}

fn wire_settings(
    ui: &MainWindow,
    settings: Rc<RefCell<Settings>>,
    display: DisplayInfo,
    paths: &Paths,
) {
    {
        let weak = ui.as_weak();
        let settings = Rc::clone(&settings);
        ui.on_toggle_auto_resolution(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut settings = settings.borrow_mut();
            settings.graphics.resolution = match settings.graphics.resolution {
                ResolutionMode::Auto => {
                    // Keep what is on screen: freeze the automatic choice as the manual one.
                    settings.graphics.scale = settings.effective_scale(&display);
                    ResolutionMode::Fixed
                }
                ResolutionMode::Fixed => ResolutionMode::Auto,
            };
            let label = match settings.graphics.resolution {
                ResolutionMode::Auto => "Çözünürlük: otomatik",
                ResolutionMode::Fixed => "Çözünürlük: elle seçildi",
            };
            apply_settings(&ui, &settings, &display);
            ui.set_status(label.into());
        });
    }

    {
        let weak = ui.as_weak();
        let settings = Rc::clone(&settings);
        ui.on_set_scale(move |value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut settings = settings.borrow_mut();
            let scale = (value.round() as u32).clamp(resolution::MIN_SCALE, resolution::MAX_SCALE);
            settings.graphics.resolution = ResolutionMode::Fixed;
            settings.graphics.scale = scale;
            apply_settings(&ui, &settings, &display);
            ui.set_status(format!("Ölçek: {scale}x").into());
        });
    }

    {
        let weak = ui.as_weak();
        let settings = Rc::clone(&settings);
        ui.on_set_fps(move |fps| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut settings = settings.borrow_mut();
            settings.graphics.target_fps = if fps >= 60 { 60 } else { 30 };
            apply_settings(&ui, &settings, &display);
            ui.set_status(format!("Hedef: {} fps", settings.graphics.target_fps).into());
        });
    }

    {
        let weak = ui.as_weak();
        let settings = Rc::clone(&settings);
        ui.on_toggle_vsync(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut settings = settings.borrow_mut();
            settings.graphics.vsync = !settings.graphics.vsync;
            apply_settings(&ui, &settings, &display);
            ui.set_status(
                format!(
                    "Dikey eşitleme: {}",
                    if settings.graphics.vsync {
                        "açık"
                    } else {
                        "kapalı"
                    }
                )
                .into(),
            );
        });
    }

    {
        let weak = ui.as_weak();
        let settings = Rc::clone(&settings);
        ui.on_toggle_shader_precompile(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut settings = settings.borrow_mut();
            settings.graphics.shader_precompile = !settings.graphics.shader_precompile;
            apply_settings(&ui, &settings, &display);
            ui.set_status(
                format!(
                    "Gölgelendirici ön derleme: {}",
                    if settings.graphics.shader_precompile {
                        "açık"
                    } else {
                        "kapalı"
                    }
                )
                .into(),
            );
        });
    }

    {
        let weak = ui.as_weak();
        let settings = Rc::clone(&settings);
        let config = paths.config.clone();
        ui.on_save_settings(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let settings = settings.borrow();
            match settings.save(&config) {
                Ok(()) => {
                    ui.set_status(format!("Ayarlar kaydedildi · {}", config.display()).into())
                }
                Err(error) => ui.set_status(format!("Kaydedilemedi: {error}").into()),
            }
        });
    }
}

fn wire_actions(ui: &MainWindow, sim: Rc<RefCell<Simulation>>) {
    {
        let weak = ui.as_weak();
        let sim = Rc::clone(&sim);
        ui.on_start_recompile(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            sim.borrow_mut().start();
            ui.set_running(true);
            ui.set_finished(false);
            ui.set_done_count(0);
            ui.set_active_index(0);
            ui.set_progress(0.0);
            ui.set_countdown(3);
            ui.set_countdown_label(SharedString::new());
            ui.set_log_line(
                "M0: aşamalar simüle ediliyor, gerçek hat M1'den itibaren bağlanır.".into(),
            );
            ui.set_status(ALL_STAGES[0].title().into());
        });
    }

    {
        let weak = ui.as_weak();
        let sim = Rc::clone(&sim);
        ui.on_cancel_recompile(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            sim.borrow_mut().cancel();
            ui.set_running(false);
            ui.set_finished(false);
            ui.set_done_count(0);
            ui.set_active_index(0);
            ui.set_progress(0.0);
            ui.set_countdown_label(SharedString::new());
            ui.set_log_line("İptal edildi.".into());
            ui.set_status("Yeniden derleme iptal edildi".into());
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_pick_package(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_package_status(
                    "Dosya seçici M1'de bağlanacak · .pkg + work.bin birlikte seçilecek".into(),
                );
                ui.set_status("Paket seçimi M1'de geliyor".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_install_components(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status("Bileşen indirici M8'de bağlanacak".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_start_game(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status("Oyun motoru M6'da bağlanacak".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_backup_save(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status("Save yedekleme M9'da bağlanacak".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_restore_save(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status("Save geri yükleme M9'da bağlanacak".into());
            }
        });
    }
}

fn wire_ticker(ui: &MainWindow, sim: Rc<RefCell<Simulation>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    timer.start(
        TimerMode::Repeated,
        Duration::from_millis(TICK_MS as u64),
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut sim = sim.borrow_mut();
            match sim.phase {
                Phase::Idle => {}
                Phase::Running => {
                    sim.acc_ms += TICK_MS;
                    while sim.acc_ms >= STAGE_MS && sim.done < ALL_STAGES.len() {
                        sim.acc_ms -= STAGE_MS;
                        sim.done += 1;
                    }
                    if sim.done >= ALL_STAGES.len() {
                        sim.phase = Phase::Finished;
                        sim.acc_ms = 0;
                        sim.countdown = 3;
                        ui.set_running(false);
                        ui.set_finished(true);
                        ui.set_done_count(ALL_STAGES.len() as i32);
                        ui.set_active_index(ALL_STAGES.len() as i32);
                        ui.set_progress(1.0);
                        ui.set_countdown(3);
                        ui.set_countdown_label("3 sn içinde oynaya geçiliyor".into());
                        ui.set_log_line("Yeniden derleme tamamlandı.".into());
                        ui.set_status("Tamamlandı".into());
                    } else {
                        ui.set_done_count(sim.done as i32);
                        ui.set_active_index(sim.done as i32);
                        ui.set_progress(progress::fraction(sim.done));
                        ui.set_log_line(
                            format!(
                                "Aşama {}/{} · {}",
                                sim.done + 1,
                                ALL_STAGES.len(),
                                ALL_STAGES[sim.done].title()
                            )
                            .into(),
                        );
                        ui.set_status(ALL_STAGES[sim.done].title().into());
                    }
                }
                Phase::Finished => {
                    sim.acc_ms += TICK_MS;
                    while sim.acc_ms >= COUNTDOWN_MS && sim.countdown > 0 {
                        sim.acc_ms -= COUNTDOWN_MS;
                        sim.countdown -= 1;
                    }
                    if sim.countdown <= 0 {
                        sim.phase = Phase::Idle;
                        ui.set_running(false);
                        ui.set_finished(false);
                        ui.set_done_count(0);
                        ui.set_active_index(0);
                        ui.set_progress(0.0);
                        ui.set_countdown_label(SharedString::new());
                        ui.set_log_line(SharedString::new());
                        ui.set_current_screen(5);
                        ui.set_status("Oynaya hazır".into());
                    } else {
                        ui.set_countdown(sim.countdown);
                        ui.set_countdown_label(
                            format!("{} sn içinde oynaya geçiliyor", sim.countdown).into(),
                        );
                    }
                }
            }
        },
    );
    timer
}
