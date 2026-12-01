use std::collections::BTreeMap;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const GAME_SINK: &str = "blackshark-game";
const CHAT_SINK: &str = "blackshark-chat";
const OWNER_PROPERTY: &str = "blackshark.routing_owner";
const PACTL_TIMEOUT: Duration = Duration::from_secs(3);
const CLEANUP_ATTEMPTS: usize = 4;
const CLEANUP_RETRY: Duration = Duration::from_millis(150);

pub enum RoutingRequest {
    SetEnabled(bool),
    SetMix(u8),
    SetRoute(u32, String),
    RemoveRule(String),
    Refresh,
    TearDown,
    Rebuild,
    HeadsetConnection(bool),
}

#[derive(Clone)]
pub struct SinkInput {
    pub id: u32,
    pub app_name: String,
    pub route: &'static str,
}

pub struct Routing {
    pub mix: u8,
    pub streams: Vec<SinkInput>,
    pub rules: BTreeMap<String, String>,
    enabled: bool,
    graph: Option<Graph>,
    pending_cleanup: Option<OwnedModules>,
    stopping: Arc<AtomicBool>,
}

struct Graph {
    target: String,
    modules: OwnedModules,
}

struct OwnedModules {
    tag: String,
    unconfirmed: Option<Part>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Part {
    GameSink,
    GameLoopback,
    ChatSink,
    ChatLoopback,
}

const PARTS: [Part; 4] = [
    Part::GameSink,
    Part::GameLoopback,
    Part::ChatSink,
    Part::ChatLoopback,
];

impl Part {
    fn sink(self) -> &'static str {
        match self {
            Self::GameSink | Self::GameLoopback => GAME_SINK,
            Self::ChatSink | Self::ChatLoopback => CHAT_SINK,
        }
    }

    fn module_name(self) -> &'static str {
        match self {
            Self::GameSink | Self::ChatSink => "module-null-sink",
            Self::GameLoopback | Self::ChatLoopback => "module-loopback",
        }
    }

    fn module_key(self) -> String {
        match self {
            Self::GameSink | Self::ChatSink => format!("sink_name={}", self.sink()),
            Self::GameLoopback | Self::ChatLoopback => format!("source={}.monitor", self.sink()),
        }
    }

    fn owns(self, module: &Value, tag: &str) -> bool {
        module["name"].as_str() == Some(self.module_name())
            && module["argument"].as_str().is_some_and(|args| {
                let matches_arg = |needle: &str| {
                    args.split(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                        .any(|arg| arg == needle)
                };
                matches_arg(&self.module_key()) && matches_arg(&format!("{OWNER_PROPERTY}={tag}"))
            })
    }

    async fn load(self, target: &str, owned: &mut OwnedModules) -> Result<()> {
        let key = self.module_key();
        let marker = format!("{OWNER_PROPERTY}={}", owned.tag);
        let mut args = vec!["load-module", self.module_name(), &key];
        let properties;
        let sink;
        match self {
            Self::GameSink | Self::ChatSink => {
                let description = if self == Self::GameSink {
                    "BlackShark-Game"
                } else {
                    "BlackShark-Chat"
                };
                properties =
                    format!("sink_properties=\"device.description={description} {marker}\"");
                args.push(&properties);
            }
            Self::GameLoopback | Self::ChatLoopback => {
                sink = format!("sink={target}");
                properties = format!("sink_input_properties=\"{marker}\"");
                args.extend([sink.as_str(), properties.as_str(), "latency_msec=1"]);
            }
        }

        // A timeout or unusable reply can hide a module the server already created.
        owned.unconfirmed = Some(self);
        let output = pactl_output(&args).await?;
        if !output.status.success() {
            owned.unconfirmed = None;
            return check_status(&args, output).map(|_| ());
        }
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u32>()
            .with_context(|| {
                format!(
                    "pactl returned no usable module ID for {}",
                    self.module_name()
                )
            })?;
        owned.unconfirmed = None;
        Ok(())
    }
}

impl OwnedModules {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            tag: format!("{}-{stamp}", std::process::id()),
            unconfirmed: None,
        }
    }

    async fn clean_up(&mut self) -> Result<()> {
        let mut last_error = None;
        for attempt in 0..CLEANUP_ATTEMPTS {
            if attempt != 0 {
                sleep(CLEANUP_RETRY).await;
            }
            match self.clean_up_once(attempt + 1 == CLEANUP_ATTEMPTS).await {
                Ok(()) if self.unconfirmed.is_none() => return Ok(()),
                Ok(()) => last_error = None,
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            anyhow!("could not verify whether a timed-out PipeWire load created a module")
        }))
    }

    async fn clean_up_once(&mut self, final_attempt: bool) -> Result<()> {
        let modules = pactl_list("modules").await?;
        if let Some(part) = self.unconfirmed {
            if modules.iter().any(|module| part.owns(module, &self.tag)) {
                self.unconfirmed = None;
            } else if !final_attempt {
                return Ok(());
            }
        }
        // Reverse creation order keeps each loopback ahead of its null sink. IDs are
        // rediscovered by exact tag rather than reused after an audio server restart.
        for part in PARTS.into_iter().rev() {
            for module in modules.iter().filter(|module| part.owns(module, &self.tag)) {
                let id = module["index"]
                    .as_u64()
                    .context("missing owned PipeWire module index")?;
                pactl(&["unload-module", &id.to_string()]).await?;
            }
        }
        Ok(())
    }
}

impl Routing {
    pub fn new(stopping: Arc<AtomicBool>) -> Self {
        Self {
            mix: 50,
            streams: Vec::new(),
            rules: BTreeMap::new(),
            enabled: false,
            graph: None,
            pending_cleanup: None,
            stopping,
        }
    }

    pub fn active(&self) -> bool {
        self.graph.is_some()
    }

    pub async fn handle(&mut self, request: RoutingRequest) -> Result<()> {
        match request {
            RoutingRequest::SetEnabled(enabled) => {
                self.enabled = enabled;
                if enabled {
                    self.start().await?;
                } else {
                    self.shutdown().await?;
                }
            }
            RoutingRequest::SetMix(mix) if mix != self.mix && self.check_routes().await? => {
                apply_mix_volumes(mix).await?;
                self.mix = mix;
            }
            RoutingRequest::SetRoute(id, route) => self.set_route(id, &route).await?,
            RoutingRequest::RemoveRule(name) => {
                self.rules.remove(&name);
            }
            RoutingRequest::Refresh if self.check_routes().await? => self.refresh_streams().await?,
            RoutingRequest::TearDown => self.shutdown().await?,
            RoutingRequest::Rebuild if self.enabled => {
                self.shutdown().await?;
                self.start().await?;
            }
            RoutingRequest::HeadsetConnection(true) if self.enabled => self.start().await?,
            RoutingRequest::HeadsetConnection(false) => {
                if let Some(graph) = &self.graph {
                    if !pactl_list("sinks")
                        .await?
                        .iter()
                        .any(|sink| sink["name"].as_str() == Some(&graph.target))
                    {
                        self.shutdown().await?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn start(&mut self) -> Result<()> {
        if self.graph.is_some() {
            return Ok(());
        }
        self.retry_cleanup().await?;
        let sinks = pactl_list("sinks").await?;
        let target = find_headset_sink(&sinks).context("No BlackShark playback sink found")?;
        ensure!(
            sinks
                .iter()
                .all(|sink| !matches!(sink["name"].as_str(), Some(GAME_SINK | CHAT_SINK))),
            "The game or chat sink already exists. Close its owner before enabling routing"
        );
        let modules = OwnedModules::new();
        let mut graph = Graph { target, modules };
        if let Err(setup_error) = graph.set_up(self.mix, &self.stopping).await {
            self.pending_cleanup = Some(graph.modules);
            return match self.retry_cleanup().await {
                Ok(()) => Err(setup_error),
                Err(cleanup_error) => {
                    Err(setup_error
                        .context(format!("PipeWire cleanup incomplete. {cleanup_error:#}")))
                }
            };
        }
        self.graph = Some(graph);
        self.refresh_streams().await
    }

    async fn refresh_streams(&mut self) -> Result<()> {
        self.streams = list_sink_inputs(&pactl_list("sinks").await?).await?;
        Ok(())
    }

    async fn set_route(&mut self, id: u32, route: &str) -> Result<()> {
        if !self.check_routes().await? {
            return Ok(());
        }
        let Some(graph) = &self.graph else {
            return Ok(());
        };
        let inputs = list_sink_inputs(&pactl_list("sinks").await?).await?;
        let input = inputs
            .iter()
            .find(|input| input.id == id)
            .context("Audio stream has ended")?;
        let sink = match route {
            "game" => GAME_SINK,
            "chat" => CHAT_SINK,
            "" => &graph.target,
            _ => bail!("Unknown audio route"),
        };
        if route.is_empty() {
            move_sink_input(id, sink).await?;
            self.rules.remove(&input.app_name);
        } else {
            for same_app in inputs
                .iter()
                .filter(|stream| stream.app_name == input.app_name)
            {
                move_sink_input(same_app.id, sink).await?;
            }
            self.rules.insert(input.app_name.clone(), route.to_owned());
        }
        self.refresh_streams().await
    }

    async fn check_routes(&mut self) -> Result<bool> {
        let Some(graph) = &self.graph else {
            return Ok(false);
        };
        match graph.verify_routes().await {
            Ok(()) => Ok(true),
            Err(verify_error) => {
                match self.shutdown().await {
                    Ok(()) => Err(verify_error),
                    Err(cleanup_error) => Err(verify_error
                        .context(format!("PipeWire cleanup incomplete. {cleanup_error:#}"))),
                }
            }
        }
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.streams.clear();
        let mut reroute = Ok(());
        if let Some(graph) = self.graph.take() {
            reroute = graph.return_active_streams().await;
            self.pending_cleanup = Some(graph.modules);
        }
        self.retry_cleanup().await?;
        reroute
    }

    async fn retry_cleanup(&mut self) -> Result<()> {
        if let Some(modules) = &mut self.pending_cleanup {
            modules.clean_up().await?;
            self.pending_cleanup = None;
        }
        Ok(())
    }
}

impl Graph {
    async fn set_up(&mut self, mix: u8, stopping: &AtomicBool) -> Result<()> {
        for part in PARTS {
            ensure!(
                !stopping.load(Ordering::Relaxed),
                "PipeWire setup cancelled"
            );
            part.load(&self.target, &mut self.modules).await?;
        }
        self.verify_routes().await?;
        ensure!(
            !stopping.load(Ordering::Relaxed),
            "PipeWire setup cancelled"
        );
        apply_mix_volumes(mix).await
    }

    async fn verify_routes(&self) -> Result<()> {
        let sinks = pactl_list("sinks").await?;
        ensure!(
            [GAME_SINK, CHAT_SINK].iter().all(|&name| sinks
                .iter()
                .any(|sink| { sink["name"].as_str() == Some(name) && self.owns_sink(sink) })),
            "The active game and chat sinks do not belong to this session"
        );
        let modules = pactl_list("modules").await?;
        ensure!(
            PARTS.iter().all(|part| modules
                .iter()
                .any(|module| part.owns(module, &self.modules.tag))),
            "The game and chat audio paths are incomplete"
        );
        Ok(())
    }

    fn owns_sink(&self, sink: &Value) -> bool {
        sink["properties"][OWNER_PROPERTY].as_str() == Some(&self.modules.tag)
    }

    async fn return_active_streams(&self) -> Result<()> {
        let sinks = pactl_list("sinks").await?;
        // Leave fallback decisions to the audio server when the device is absent.
        if !sinks
            .iter()
            .any(|sink| sink["name"].as_str() == Some(&self.target))
        {
            return Ok(());
        }
        for stream in list_sink_inputs(&sinks).await? {
            let name = match stream.route {
                "game" => GAME_SINK,
                "chat" => CHAT_SINK,
                _ => continue,
            };
            if sinks
                .iter()
                .any(|sink| sink["name"].as_str() == Some(name) && self.owns_sink(sink))
            {
                move_sink_input(stream.id, &self.target).await?;
            }
        }
        Ok(())
    }
}

fn find_headset_sink(sinks: &[Value]) -> Option<String> {
    sinks
        .iter()
        .filter_map(|sink| sink["name"].as_str())
        .find(|name| {
            let lower = name.to_ascii_lowercase();
            lower.contains("blackshark_v3") || lower.contains("blackshark v3")
        })
        .map(str::to_owned)
}

async fn list_sink_inputs(sinks: &[Value]) -> Result<Vec<SinkInput>> {
    let inputs = pactl_list("sink-inputs").await?;
    Ok(inputs
        .iter()
        .filter_map(|input| {
            if input["client"].is_null() {
                return None;
            }
            let id = u32::try_from(input["index"].as_u64()?).ok()?;
            let name = &input["properties"];
            let app_name = name["application.process.binary"]
                .as_str()
                .or_else(|| name["application.name"].as_str())
                .unwrap_or("Unknown")
                .to_owned();
            let sink_id = input["sink"].as_u64();
            let route = match sinks
                .iter()
                .find(|sink| sink["index"].as_u64() == sink_id)
                .and_then(|sink| sink["name"].as_str())
            {
                Some(GAME_SINK) => "game",
                Some(CHAT_SINK) => "chat",
                _ => "",
            };
            Some(SinkInput {
                id,
                app_name,
                route,
            })
        })
        .collect())
}

async fn move_sink_input(id: u32, target: &str) -> Result<()> {
    pactl(&["move-sink-input", &id.to_string(), target]).await?;
    Ok(())
}

async fn apply_mix_volumes(mix: u8) -> Result<()> {
    let mix = mix.min(100);
    let game_pct = mix.saturating_mul(2).min(100);
    let chat_pct = (100 - mix).saturating_mul(2).min(100);
    for (sink, pct) in [(GAME_SINK, game_pct), (CHAT_SINK, chat_pct)] {
        pactl(&["set-sink-volume", sink, &format!("{pct}%")]).await?;
    }
    Ok(())
}

async fn pactl_list(kind: &str) -> Result<Vec<Value>> {
    let output = pactl(&["--format=json", "list", kind]).await?;
    serde_json::from_slice(&output.stdout).with_context(|| format!("Invalid pactl {kind} response"))
}

async fn pactl(args: &[&str]) -> Result<Output> {
    check_status(args, pactl_output(args).await?)
}

async fn pactl_output(args: &[&str]) -> Result<Output> {
    let mut command = Command::new("pactl");
    command.args(args).kill_on_drop(true);
    timeout(PACTL_TIMEOUT, command.output())
        .await
        .with_context(|| format!("pactl {} timed out", args.join(" ")))?
        .with_context(|| format!("Could not run pactl {}", args.join(" ")))
}

fn check_status(args: &[&str], output: Output) -> Result<Output> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("pactl {} failed. {}", args.join(" "), stderr.trim());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rollback_matches_the_module_part_and_exact_owner() {
        let null_sink = json!({
            "name": "module-null-sink",
            "argument": "sink_name=blackshark-game sink_properties=\"device.description=BlackShark-Game blackshark.routing_owner=100-123\"",
        });
        let loopback = json!({
            "name": "module-loopback",
            "argument": "source=blackshark-game.monitor sink=alsa_fixture sink_input_properties=\"blackshark.routing_owner=100-123\"",
        });
        assert!(Part::GameSink.owns(&null_sink, "100-123"));
        assert!(Part::GameLoopback.owns(&loopback, "100-123"));
        assert!(!Part::GameSink.owns(&loopback, "100-123"));
        assert!(!Part::ChatSink.owns(&null_sink, "100-123"));
        assert!(!Part::GameSink.owns(&null_sink, "100-12"));
    }
}
