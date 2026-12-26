#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod scan;
mod workspace;

use std::{path::PathBuf, sync::atomic::AtomicBool};

use gpui_kit::{
    assets::AllAssets as AppAssets,
    component::{
        WindowExt as _,
        button::{Button, ButtonVariants},
    },
    *,
};

fn main() -> std::process::ExitCode {
    let mut args = std::env::args_os().skip(1);
    if let Some(flag) = args.next() {
        let directory_only = flag == "--walk";
        if (flag == "--scan" || directory_only)
            && let Some(path) = args.next()
        {
            return match scan::scan(
                &PathBuf::from(path),
                &AtomicBool::new(false),
                directory_only,
                &scan::Progress::new(),
            ) {
                Ok(tree) => {
                    let (files, folders) = tree.counts();
                    let allocated = if tree.mft() {
                        format!("{} allocated bytes", tree.entry(0).bytes(true))
                    } else {
                        "allocated size unavailable".into()
                    };
                    println!(
                        "{} | {:.3} s | {files} files | {folders} folders | {} logical bytes | {allocated} | {} skipped | {} allocation estimates",
                        tree.method(),
                        tree.elapsed().as_secs_f64(),
                        tree.entry(0).bytes(false),
                        tree.skipped(),
                        tree.estimated(),
                    );
                    println!(
                        "Inventory and directory totals {:.3} s | Child lists and sorting {:.3} s",
                        tree.inventory_elapsed().as_secs_f64(),
                        (tree.elapsed() - tree.inventory_elapsed()).as_secs_f64(),
                    );
                    #[cfg(windows)]
                    if let Some(timing) = tree.ntfs_timing() {
                        println!("{timing}");
                    }
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("Scan failed: {error}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
        eprintln!("Usage: fasttree [--scan PATH | --walk PATH]");
        return std::process::ExitCode::FAILURE;
    }

    gpui_kit::application()
        .with_assets(AppAssets)
        .run(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::sync_system_appearance(None, cx);
            gpui_kit::component::Theme::update(cx, apply_brand_colors);
            let bounds = Bounds::centered(None, size(px(1170.), px(790.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(820.), px(610.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("FastTree".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let view = cx.new(|cx| workspace::Workspace::new(window, cx));
                    if !is_elevated() {
                        window.defer(cx, |window, cx| {
                            window.open_dialog(cx, |dialog, _, _| {
                                dialog
                                    .title("Run FastTree as administrator?")
                                    .child(
                                        "FastTree is designed to run as administrator so it can scan drives directly and faster.",
                                    )
                                    .footer(
                                        div()
                                            .flex()
                                            .justify_end()
                                            .gap_2()
                                            .child(
                                                Button::new("admin-continue")
                                                    .outline()
                                                    .label("Continue without")
                                                    .on_click(|_, window, cx| {
                                                        window.close_dialog(cx);
                                                    }),
                                            )
                                            .child(
                                                Button::new("admin-relaunch")
                                                    .primary()
                                                    .label("Relaunch as administrator")
                                                    .on_click(|_, window, cx| {
                                                        if relaunch_as_admin() {
                                                            cx.quit();
                                                        } else {
                                                            window.push_notification(
                                                                "Couldn’t relaunch as administrator.",
                                                                cx,
                                                            );
                                                        }
                                                    }),
                                            ),
                                    )
                            });
                        });
                    }
                    view
                },
            )
            .detach_and_log_err(cx);
        });
    std::process::ExitCode::SUCCESS
}

#[cfg(windows)]
fn is_elevated() -> bool {
    // SAFETY: IsUserAnAdmin takes no arguments and only queries the current process token.
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(not(windows))]
fn is_elevated() -> bool {
    true
}

#[cfg(windows)]
fn relaunch_as_admin() -> bool {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt};

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let verb = wide(OsStr::new("runas"));
    let file = wide(exe.as_os_str());
    // SAFETY: both strings are NUL-terminated and outlive the call; ShellExecuteW copies them.
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value <= 32 on failure, including a declined UAC prompt.
    result as usize > 32
}

#[cfg(not(windows))]
fn relaunch_as_admin() -> bool {
    false
}

pub(crate) fn apply_brand_colors(theme: &mut gpui_kit::component::Theme) {
    let dark = theme.is_dark();
    let colors = &mut theme.colors;
    if dark {
        colors.primary = rgb(0x3b82f6).into();
        colors.primary_hover = rgb(0x2563eb).into();
        colors.primary_active = rgb(0x1d4ed8).into();
        colors.primary_foreground = white();
        colors.ring = rgb(0x60a5fa).into();
    } else {
        colors.primary = rgb(0x2454b8).into();
        colors.primary_hover = rgb(0x204aa2).into();
        colors.primary_active = rgb(0x1c408c).into();
        colors.primary_foreground = white();
        colors.ring = rgb(0x5484e3).into();
    }
}
