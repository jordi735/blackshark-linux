mod desktop;
mod pipewire;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use pipewire::{Routing, RoutingRequest};
use slint::{ComponentHandle, ModelRc, VecModel};
use tokio::io::AsyncBufReadExt;
use tokio::sync::{mpsc, oneshot};
use zbus::Connection;

slint::include_modules!();

fn show_routing(window: &slint::Weak<MainWindow>, routing: &Routing, error: String) {
    let streams: Vec<_> = routing
        .streams
        .iter()
        .map(|stream| SinkInputRow {
            id: stream.id as i32,
            name: stream.app_name.as_str().into(),
            route: stream.route.into(),
        })
        .collect();
    let rules: Vec<_> = routing
        .rules
        .iter()
        .map(|(name, route)| RouteRule {
            app_name: name.as_str().into(),
            route: route.as_str().into(),
        })
        .collect();
    let active = routing.active();
    let mix = routing.mix;
    let window = window.clone();
    slint::invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            window.set_streams(ModelRc::new(VecModel::from(streams)));
            window.set_rules(ModelRc::new(VecModel::from(rules)));
            window.set_sinks_active(active);
            window.set_game_chat_mix(mix.into());
            window.set_routing_error(error.into());
        }
    })
    .ok();
}

async fn run_routing(
    window: slint::Weak<MainWindow>,
    mut requests: mpsc::UnboundedReceiver<RoutingRequest>,
    mut stop: oneshot::Receiver<()>,
    stopping: Arc<AtomicBool>,
) -> Result<()> {
    let mut routing = Routing::new(stopping);
    loop {
        let request = tokio::select! {
            biased;
            _ = &mut stop => break,
            request = requests.recv() => request,
        };
        let Some(request) = request else { break };
        let error = match routing.handle(request).await {
            Ok(()) => String::new(),
            Err(error) => format!("{error:#}"),
        };
        if stop.try_recv().is_ok() {
            break;
        }
        show_routing(&window, &routing, error);
    }
    requests.close();
    routing.shutdown().await
}

fn wire_routing(window: &MainWindow, requests: &mpsc::UnboundedSender<RoutingRequest>) {
    let tx = requests.clone();
    window.on_set_game_chat_mix(move |mix| {
        let _ = tx.send(RoutingRequest::SetMix(mix.clamp(0, 100) as u8));
    });
    let tx = requests.clone();
    window.on_set_route(move |id, route| {
        let _ = tx.send(RoutingRequest::SetRoute(id as u32, route.to_string()));
    });
    let tx = requests.clone();
    window.on_remove_rule(move |name| {
        let _ = tx.send(RoutingRequest::RemoveRule(name.to_string()));
    });
    let tx = requests.clone();
    window.on_refresh_streams(move || {
        let _ = tx.send(RoutingRequest::Refresh);
    });
    let tx = requests.clone();
    window.on_teardown_sinks(move || {
        let _ = tx.send(RoutingRequest::TearDown);
    });
    let tx = requests.clone();
    window.on_rebuild_sinks(move || {
        let _ = tx.send(RoutingRequest::Rebuild);
    });
    let tx = requests.clone();
    window.on_toggle_pipewire(move |enabled| {
        let _ = tx.send(RoutingRequest::SetEnabled(enabled));
    });
}

async fn follow_journal(
    window: slint::Weak<MainWindow>,
    start: oneshot::Receiver<()>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        result = start => if result.is_err() { return Ok(()) },
    }

    let mut child = tokio::process::Command::new("journalctl")
        .args([
            "--user",
            "-u",
            "blacksharkd",
            "-f",
            "-n",
            "100",
            "--no-pager",
        ])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let mut buffer = VecDeque::new();
    let read_result = loop {
        let line = tokio::select! {
            biased;
            _ = &mut stop => break Ok(()),
            line = lines.next_line() => line,
        };
        match line {
            Ok(Some(line)) => {
                buffer.push_front(line);
                if buffer.len() > 200 {
                    buffer.pop_back();
                }
                let lines: Vec<_> = buffer
                    .iter()
                    .map(|line| LogLine {
                        text: line.as_str().into(),
                    })
                    .collect();
                let window = window.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(window) = window.upgrade() {
                        window.set_log_lines(ModelRc::new(VecModel::from(lines)));
                    }
                })
                .ok();
            }
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };
    child.kill().await?;
    read_result?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let conn = Connection::session().await?;
    let window = MainWindow::new()?;
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_game_chat_mix(50);

    let (routing_tx, routing_rx) = mpsc::unbounded_channel();
    let (routing_stop_tx, routing_stop_rx) = oneshot::channel();
    let routing_stopping = Arc::new(AtomicBool::new(false));
    let routing_task = tokio::spawn(run_routing(
        window.as_weak(),
        routing_rx,
        routing_stop_rx,
        routing_stopping.clone(),
    ));
    wire_routing(&window, &routing_tx);

    let (log_start_tx, log_start_rx) = oneshot::channel();
    let (log_stop_tx, log_stop_rx) = oneshot::channel();
    let log_task = tokio::spawn(follow_journal(window.as_weak(), log_start_rx, log_stop_rx));
    let log_start = RefCell::new(Some(log_start_tx));
    window.on_show_daemon_logs(move || {
        if let Some(start) = log_start.borrow_mut().take() {
            let _ = start.send(());
        }
    });

    desktop::connect(&window, conn, routing_tx.clone());
    desktop::connect_systemd(&window);

    let run_result = window.run();
    let _ = log_stop_tx.send(());
    routing_stopping.store(true, Ordering::Relaxed);
    let _ = routing_stop_tx.send(());
    let (logs, routing) = tokio::join!(log_task, routing_task);
    logs??;
    routing??;
    run_result?;
    Ok(())
}
