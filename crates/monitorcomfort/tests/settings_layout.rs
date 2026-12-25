use std::ops::ControlFlow;
use std::rc::Rc;

use i_slint_backend_testing::{ElementHandle, ElementRoot, init_no_event_loop};
use monitorcomfort::ui::{MonitorRowData, SettingsWindow};
use monitorcomfort_core::settings::SettingsPage;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalSize, VecModel};

const NO_PAGE: i32 = -1;
const LONG_TEXT: &str = "A long notice that has to wrap over several lines instead of pushing the \
                         page wider than the window it is shown in, whatever size that window is.";

/// Opens the window with long notices and every optional row showing.
fn open_crowded_window() -> SettingsWindow {
    let window = SettingsWindow::new().expect("settings window builds");
    window.set_monitors(
        Rc::new(VecModel::from(vec![MonitorRowData {
            id: "long".into(),
            name: LONG_TEXT.into(),
            support_text: LONG_TEXT.into(),
            is_adjustable: true,
            enabled: true,
            brightness_offset: -50,
            offset_text: "-50".into(),
        }]))
        .into(),
    );
    window.set_status_text(LONG_TEXT.into());
    window.set_general_notice(LONG_TEXT.into());
    window.set_ddc_notice(LONG_TEXT.into());
    window.set_fullscreen_notice(LONG_TEXT.into());
    window.set_location_message(LONG_TEXT.into());
    window.set_schedule_time_hint(LONG_TEXT.into());
    window.set_room_light_time_hint(LONG_TEXT.into());
    window.set_calibration_summary(LONG_TEXT.into());
    window.set_camera_status(LONG_TEXT.into());
    window.set_camera_enabled(true);
    window.set_camera_busy(true);
    window.set_has_camera_choice(true);
    window.set_camera_names(Rc::new(VecModel::from(vec![LONG_TEXT.into()])).into());
    window.set_selected_camera_index(0);
    window.show().expect("window shows");
    window
}

/// Returns how many elements are visible, and those that reach past the right window edge.
/// Oversized layouts only grow rightwards; the busy bar's clipped animation starts left of its track.
fn scan_elements(window: &SettingsWindow, window_width: f32) -> (usize, Vec<String>) {
    let mut visible = 0;
    let mut overflowing = Vec::new();
    window
        .root_element()
        .visit_descendants(|element: ElementHandle| -> ControlFlow<()> {
            visible += 1;
            let left = element.absolute_position().x;
            let right = left + element.size().width;
            if right > window_width + 0.5 {
                overflowing.push(format!(
                    "{:?} {:?} spans {left}..{right}",
                    element.type_name().unwrap_or_default(),
                    element.accessible_label().unwrap_or_default(),
                ));
            }
            ControlFlow::Continue(())
        });
    (visible, overflowing)
}

#[test]
fn every_page_fits_the_window_width() {
    init_no_event_loop();
    let window = open_crowded_window();
    let mut failures = Vec::new();
    for scale_factor in [1.0, 1.5] {
        window
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        // Minimum, default and enlarged sizes, and one tall enough that no row is scrolled out of view.
        for (width, height) in [
            (620.0, 520.0),
            (680.0, 640.0),
            (1100.0, 800.0),
            (620.0, 3000.0),
        ] {
            window.window().set_size(LogicalSize::new(width, height));
            window.set_selected_page(NO_PAGE);
            let (elements_around_page, _) = scan_elements(&window, width);
            for page in SettingsPage::ALL {
                window.set_selected_page(page.index() as i32);
                for calibrating in [false, true] {
                    window.set_calibrating(calibrating);
                    let (visible, overflowing) = scan_elements(&window, width);
                    assert!(visible > elements_around_page, "{page:?} showed nothing");
                    failures.extend(
                        overflowing
                            .iter()
                            .map(|element| format!("{width}x{height} {page:?}: {element}")),
                    );
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
