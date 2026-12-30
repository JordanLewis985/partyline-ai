//! The app window. It shows the hub's own page, so it is small and starts fast.

use anyhow::{Context, Result};
use serde_json::json;

use crate::config::Config;
use crate::{cli, process};

/// The page's address with a code that lets it in once. The key itself is not
/// put in an address: other people on a shared computer can see how a browser
/// was started.
async fn address(http: &reqwest::Client, config: &Config) -> Result<String> {
    let answer = cli::post(http, config, "/local/code", json!({})).await?;
    let code = answer["code"].as_str().context("the hub gave no code")?;
    Ok(format!("http://127.0.0.1:{}/#code={code}", config.port))
}

pub fn open(browser: bool) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let http = process::http();
    let config = runtime.block_on(process::ensure_hub(&http))?;
    let address = runtime.block_on(address(&http, &config))?;
    #[cfg(any(windows, target_os = "macos"))]
    if !browser {
        // Brings the hub back if it closes while the window is open.
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                let _ = process::ensure_hub(&http).await;
            }
        });
        return show(&address, config.port);
    }
    let _ = browser;
    open_link(&address)
}

/// Opens an address in the person's web browser.
fn open_link(url: &str) -> Result<()> {
    #[cfg(windows)]
    let mut command = {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url).spawn()?;
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn show(url: &str, port: u16) -> Result<()> {
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::window::WindowBuilder;
    use wry::{NewWindowResponse, WebContext, WebViewBuilder};

    let events = EventLoop::new();
    #[cfg(target_os = "macos")]
    let menu = menu()?;
    let window = WindowBuilder::new()
        .with_title("Partyline")
        .with_inner_size(LogicalSize::new(1080.0, 760.0))
        .with_min_inner_size(LogicalSize::new(420.0, 420.0))
        .with_window_icon(icon())
        .build(&events)?;
    let home = format!("http://127.0.0.1:{port}/");
    let mut context = WebContext::new(Some(crate::config::ensure_home()?.join("window")));
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_url(url)
        // Links in messages open in the real browser, never in here.
        .with_navigation_handler(move |to| {
            let stays = to.starts_with(&home);
            if !stays {
                open_web(&to);
            }
            stays
        })
        .with_new_window_req_handler(|to, _| {
            open_web(&to);
            NewWindowResponse::Deny
        })
        .build(&window)?;
    events.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        let _keep = (&view, &window);
        #[cfg(target_os = "macos")]
        let _keep = &menu;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *flow = ControlFlow::Exit;
        }
    });
}

/// On a Mac, copy, paste and quit only work from the keyboard when they are in
/// the menu.
#[cfg(target_os = "macos")]
fn menu() -> Result<muda::Menu> {
    use muda::{Menu, PredefinedMenuItem as Item, Submenu};
    let app = Submenu::with_items(
        "Partyline",
        true,
        &[
            &Item::hide(None),
            &Item::hide_others(None),
            &Item::separator(),
            &Item::quit(None),
        ],
    )?;
    let edit = Submenu::with_items(
        "Edit",
        true,
        &[
            &Item::undo(None),
            &Item::redo(None),
            &Item::separator(),
            &Item::cut(None),
            &Item::copy(None),
            &Item::paste(None),
            &Item::select_all(None),
        ],
    )?;
    let menu = Menu::with_items(&[&app, &edit])?;
    menu.init_for_nsapp();
    Ok(menu)
}

#[cfg(any(windows, target_os = "macos"))]
fn open_web(url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        let _ = open_link(url);
    }
}

/// Two speech bubbles on a shared line, drawn here to save an image file.
#[cfg(any(windows, target_os = "macos"))]
fn icon() -> Option<tao::window::Icon> {
    const SIZE: i32 = 64;
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];
    let mut dot = |cx: i32, cy: i32, r: i32, color: [u8; 3]| {
        for y in 0..SIZE {
            for x in 0..SIZE {
                if (x - cx).pow(2) + (y - cy).pow(2) <= r * r {
                    let at = ((y * SIZE + x) * 4) as usize;
                    pixels[at..at + 3].copy_from_slice(&color);
                    pixels[at + 3] = 255;
                }
            }
        }
    };
    for x in 14..=50 {
        dot(x, 32, 3, [0x8a, 0x8f, 0x98]);
    }
    dot(16, 32, 14, [0xd9, 0x77, 0x57]);
    dot(48, 32, 14, [0x1a, 0x9f, 0x7c]);
    tao::window::Icon::from_rgba(pixels, SIZE as u32, SIZE as u32).ok()
}
