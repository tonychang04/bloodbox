//! The HTML of the website. These functions only turn what they get into pages.

use bloodbox_agent::protocol::Process;
use maud::{DOCTYPE, Html, html};

use crate::live::Output;
use crate::sandboxes::{CommandResult, DEFAULT_TIMEOUT_MINUTES, MAX_TIMEOUT_MINUTES, ServerInfo};
use crate::store::{Sandbox, Snapshot, State as SandboxState};

const REPOSITORY: &str = "https://github.com/tonychang04/bloodbox";

fn page(title: &str, signed_in: bool, body: &Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="light dark";
                title { (title) }
                link rel="stylesheet" href="/style.css";
            }
            body {
                header.top {
                    a.logo href="/" { "bloodbox" }
                    nav {
                        a href=(REPOSITORY) { "GitHub" }
                        @if signed_in {
                            a href="/app" { "Sandboxes" }
                            form method="post" action="/logout" { button.link { "Sign out" } }
                        } @else {
                            a href="/app" { "Control panel" }
                        }
                    }
                }
                main { (body) }
            }
        }
    }
}

pub(super) fn error(message: &str) -> Html {
    let body = html! {
        h1 { "That didn't work" }
        p.notice role="alert" { (message) }
        p { a href="/app" { "Back to your sandboxes" } }
    };
    page("Error · bloodbox", false, &body)
}

pub(super) fn landing() -> Html {
    let example = r#"curl -X POST https://your-server/v1/sandboxes \
  -H "Authorization: Bearer $BLOODBOX_API_KEY" -d '{"name":"demo"}'

curl -X POST https://your-server/v1/sandboxes/$ID/exec \
  -H "Authorization: Bearer $BLOODBOX_API_KEY" \
  -d '{"command":"python3 -c \"print(6 * 7)\""}'"#;
    let body = html! {
        section.hero {
            h1 { "Run code you don't trust on a server you own" }
            p.lead {
                "bloodbox gives each AI agent its own Linux microVM. Start one, run commands in it, "
                "then throw it away."
            }
            p.actions {
                a.button href=(REPOSITORY) { "Get it on GitHub" }
                a href="/app" { "Open the control panel" }
            }
        }
        pre.example { code { (example) } }
        section.features {
            div {
                h2 { "Its own kernel" }
                p { "On a server with KVM, every sandbox is a Firecracker microVM, not a container on a shared kernel." }
            }
            div {
                h2 { "A closed network" }
                p { "Sandboxes never reach your server, each other or your private network. You can limit them to a few websites, too." }
            }
            div {
                h2 { "See it running" }
                p { "Open a terminal in your browser, or share a web server from a sandbox with a link." }
            }
            div {
                h2 { "Pause, save and fork" }
                p { "On a server with KVM, save a sandbox with its running programs, continue it later, or start copies." }
            }
            div {
                h2 { "More from one server" }
                p { "Idle sandboxes use little memory, so bloodbox can promise more than the server has." }
            }
        }
        p.small { "bloodbox is an experiment. Don't use it for anything that matters yet." }
    };
    page(
        "bloodbox: self-hosted sandboxes for AI agents",
        false,
        &body,
    )
}

pub(super) fn login(problem: Option<&str>) -> Html {
    let body = html! {
        section.narrow {
            h1 { "Sign in" }
            @if let Some(problem) = problem { p.notice role="alert" { (problem) } }
            form.stack method="post" action="/login" {
                label for="key" { "API key" }
                input #key type="password" name="key" required autofocus autocomplete="current-password";
                p.small { "The value of " code { "BLOODBOX_API_KEY" } " on your server." }
                button { "Sign in" }
            }
        }
    };
    page("Sign in · bloodbox", false, &body)
}

pub(super) fn overview(info: &ServerInfo, all: &[Sandbox], snapshots: &[Snapshot]) -> Html {
    let body = html! {
        h1 { "Sandboxes" }
        (usage(info))
        @if all.is_empty() {
            p.empty { "No sandboxes yet. Create the first one below." }
        } @else {
            div.scroll { table {
                thead { tr { th { "Name" } th { "State" } th { "Size" } th { "Image" } th { "Expires" } } }
                tbody {
                    @for found in all {
                        tr {
                            td { a href={ "/app/sandboxes/" (found.id) } { (display_name(found)) } }
                            td { (badge(found.state)) }
                            td { (found.cpus) " CPU, " (found.memory_mb) " MB" }
                            td { (found.image) }
                            td { (time(&found.expires_at)) }
                        }
                    }
                }
            } }
        }
        @if !snapshots.is_empty() { (snapshot_list(snapshots)) }
        section.card {
            h2 { "New sandbox" }
            form.grid method="post" action="/app" {
                label { "Name (optional)"
                    input name="name" maxlength="40" pattern="[a-z0-9\\-]*" placeholder="my-agent"
                        title="Lowercase letters, digits and hyphens";
                }
                label { "Image"
                    select name="image" {
                        @for image in &info.images { option selected[image == "default"] { (image) } }
                    }
                }
                label { "CPUs" input type="number" name="cpus" value="1" min="1" max="8" required; }
                label { "Memory in MB"
                    input type="number" name="memory_mb" value="512" min="128" max="16384" required;
                }
                label { "Minutes it can run"
                    input type="number" name="timeout_minutes" value=(DEFAULT_TIMEOUT_MINUTES)
                        min="1" max=(MAX_TIMEOUT_MINUTES) required;
                }
                @if info.can_save {
                    label { "When its time is up"
                        select name="when_over" {
                            option value="delete" { "Delete it" }
                            option value="pause" { "Pause it" }
                        }
                    }
                }
                label { "Internet access"
                    select name="internet" {
                        option value="on" { "Everything" }
                        @if info.can_filter { option value="some" { "Only the hosts below" } }
                        option value="off" { "None" }
                    }
                }
                @if info.can_filter {
                    label { "Hosts, one per line"
                        textarea name="allow_hosts" rows="2" placeholder="*.pypi.org" spellcheck="false" {}
                    }
                }
                button { "Create sandbox" }
            }
        }
    };
    page("Sandboxes · bloodbox", true, &body)
}

fn usage(info: &ServerInfo) -> Html {
    let (used, limits) = (&info.used, &info.limits);
    let rows = [
        ("Sandboxes", used.sandboxes, limits.max_sandboxes, ""),
        ("CPUs promised", used.cpus, limits.cpus, ""),
        ("Memory promised", used.memory_mb, limits.memory_mb, " MB"),
        ("Paused and saved", used.saved, limits.max_saved, ""),
    ];
    let shown = if info.can_save { 4 } else { 3 };
    html! {
        section.usage aria-label="Server use" {
            @for (label, used, limit, unit) in rows.into_iter().take(shown) {
                div {
                    span { (label) }
                    strong { (used) " of " (limit) (unit) }
                    progress max=(limit) value=(used) aria-label=(label) {}
                }
            }
        }
    }
}

fn snapshot_list(all: &[Snapshot]) -> Html {
    html! {
        h2 { "Snapshots" }
        div.scroll { table {
            thead { tr { th { "Name" } th { "Size" } th { "Image" } th { "Saved" } th { "" } } }
            tbody {
                @for found in all {
                    @let name = name_or_id(&found.name, &found.id);
                    @let path = format!("/app/snapshots/{}", found.id);
                    tr {
                        td { (name) }
                        td { (found.cpus) " CPU, " (found.memory_mb) " MB" }
                        td { (found.image) }
                        td { (time(&found.created_at)) }
                        td.buttons {
                            form method="post" action={ (path) "/start" } {
                                button.quiet aria-label={ "Start a sandbox from " (name) } { "Start" }
                            }
                            form method="post" action={ (path) "/delete" } {
                                button.danger aria-label={ "Delete snapshot " (name) } { "Delete" }
                            }
                        }
                    }
                }
            }
        } }
    }
}

/// What the page of a running sandbox shows about its inside.
#[derive(Default)]
pub(super) struct Inside {
    pub(super) processes: Vec<Process>,
    /// Port numbers and their links.
    pub(super) ports: Vec<(u16, String)>,
}

pub(super) fn sandbox(
    found: &Sandbox,
    inside: &Inside,
    can_save: bool,
    command: &str,
    result: Option<&CommandResult>,
) -> Html {
    let path = format!("/app/sandboxes/{}", found.id);
    let body = html! {
        p { a href="/app" { "← All sandboxes" } }
        div.title { h1 { (display_name(found)) } (badge(found.state)) }
        @if !found.reason.is_empty() { p.notice { (found.reason) } }
        dl {
            dt { "ID" } dd { code { (found.id) } }
            dt { "Size" } dd { (found.cpus) " CPU, " (found.memory_mb) " MB" }
            dt { "Image" } dd { (found.image) }
            dt { "Internet" } dd {
                @if found.internet { "Everything" }
                @else if found.allow_hosts.is_empty() { "None" }
                @else { "Only " (found.allow_hosts.join(", ")) }
            }
            @if !found.secrets.is_empty() {
                dt { "Secrets for" }
                dd { @for secret in &found.secrets { (secret.host) " (" (secret.header) ") " } }
            }
            dt { "Created" } dd { (time(&found.created_at)) }
            dt { "Expires" } dd {
                (time(&found.expires_at))
                @if found.pause_on_timeout && !found.expires_at.is_empty() { ", then it's paused" }
            }
        }
        // Shown even if the sandbox expired while the command finished.
        @if let Some(result) = result {
            section.card { h2 { "Result" } (output(result)) }
        }
        @if found.state == SandboxState::Running {
            section.card {
                h2 { "Run a command" }
                form.stack method="post" action=(path) {
                    label for="command" { "Command" }
                    textarea #command name="command" rows="3" required spellcheck="false" { (command) }
                    button { "Run" }
                }
                p { a href={ (path) "/terminal" } { "Open a terminal" } }
            }
            (process_card(&path, &inside.processes))
            (port_card(&path, &inside.ports))
            section.card {
                h2 { "Download a file" }
                form.row method="get" action={ (path) "/file" } {
                    label for="path" { "Path" }
                    input #path name="path" required pattern="/.*" placeholder="/work/result.txt"
                        title="Starts with /";
                    button.quiet { "Download" }
                }
            }
            section.card {
                h2 { "Keep it at least" }
                form.row method="post" action={ (path) "/extend" } {
                    label for="minutes" { "Minutes from now" }
                    input #minutes type="number" name="timeout_minutes" value=(DEFAULT_TIMEOUT_MINUTES)
                        min="1" max=(MAX_TIMEOUT_MINUTES) required;
                    button.quiet { "Extend" }
                }
            }
            @if can_save { (save_card(&path)) }
        }
        @if found.state == SandboxState::Paused {
            section.card {
                h2 { "Paused" }
                p { "Everything is saved, and its programs continue when you resume it." }
                form.row method="post" action={ (path) "/resume" } {
                    label for="minutes" { "Minutes until it's deleted" }
                    input #minutes type="number" name="timeout_minutes" value=(DEFAULT_TIMEOUT_MINUTES)
                        min="1" max=(MAX_TIMEOUT_MINUTES) required;
                    button { "Resume" }
                }
            }
        }
        form method="post" action={ (path) "/delete" } {
            button.danger { "Delete sandbox" }
            p.small { "This deletes its files too, and can't be undone." }
        }
    };
    page(&format!("{} · bloodbox", display_name(found)), true, &body)
}

fn output(result: &CommandResult) -> Html {
    html! {
        div.output role="status" {
            p {
                @if result.timed_out { "Stopped: it took too long." }
                @else if let Some(code) = result.exit_code { "Exit code " (code) }
                @else { "The command was killed." }
                @if result.truncated { " Some output was cut off." }
            }
            @if !result.stdout.is_empty() { pre { (result.stdout) } }
            @if !result.stderr.is_empty() { h3 { "Errors" } pre { (result.stderr) } }
            @if result.stdout.is_empty() && result.stderr.is_empty() { p.small { "No output." } }
        }
    }
}

fn process_card(path: &str, all: &[Process]) -> Html {
    html! {
        section.card {
            h2 { "Background programs" }
            @if !all.is_empty() {
                ul.plain {
                    @for program in all {
                        li {
                            a href={ (path) "/processes/" (program.id) } { code { (program.command) } }
                            " " (process_state(program))
                        }
                    }
                }
            }
            form.row method="post" action={ (path) "/processes" } {
                label for="program" { "Start one" }
                input #program name="command" required placeholder="python3 -m http.server 8000";
                button.quiet { "Start" }
            }
        }
    }
}

fn process_state(program: &Process) -> Html {
    html! {
        @if program.running { span.badge.running { "running" } }
        @else if let Some(code) = program.exit_code { span.badge { "ended with exit code " (code) } }
        @else { span.badge { "killed" } }
    }
}

fn port_card(path: &str, ports: &[(u16, String)]) -> Html {
    html! {
        section.card {
            h2 { "Share a web server" }
            p.small { "Anyone with the link can open it, until you remove it." }
            @if !ports.is_empty() {
                ul.plain {
                    @for (port, url) in ports {
                        li.row {
                            "Port " (port) ": "
                            a href=(url) target="_blank" rel="noopener noreferrer" { (url) }
                            form method="post" action={ (path) "/ports/" (port) "/delete" } {
                                button.quiet aria-label={ "Remove the link to port " (port) } { "Remove" }
                            }
                        }
                    }
                }
            }
            form.row method="post" action={ (path) "/ports" } {
                label for="port" { "Port" }
                input #port type="number" name="port" min="1" max="65535" required placeholder="8000";
                button.quiet { "Make a link" }
            }
        }
    }
}

/// Pausing, saving and forking a running sandbox.
fn save_card(path: &str) -> Html {
    html! {
        section.card {
            h2 { "Pause, save or copy" }
            form.row method="post" action={ (path) "/pause" } {
                button.quiet { "Pause" }
                span.small { "Frees its CPUs and memory. Its programs continue when you resume it." }
            }
            form.row method="post" action={ (path) "/snapshot" } {
                label for="snapshot-name" { "Snapshot name" }
                input #snapshot-name name="name" maxlength="40" pattern="[a-z0-9\\-]*"
                    placeholder="ready-to-work" title="Lowercase letters, digits and hyphens";
                button.quiet { "Save snapshot" }
            }
            form.row method="post" action={ (path) "/fork" } {
                label for="count" { "Copies" }
                input #count type="number" name="count" value="1" min="1" required;
                button.quiet { "Fork" }
            }
        }
    }
}

pub(super) fn terminal(found: &Sandbox) -> Html {
    let body = html! {
        p { a href={ "/app/sandboxes/" (found.id) } { "← " (display_name(found)) } }
        div #terminal {}
        noscript { p.notice { "The terminal needs JavaScript." } }
        link rel="stylesheet" href="/xterm.css";
        script src="/xterm.js" {}
        script src="/addon-fit.js" {}
        script src="/terminal.js" {}
    };
    let title = format!("Terminal of {} · bloodbox", display_name(found));
    page(&title, true, &body)
}

pub(super) fn process(found: &Sandbox, shown: &Output) -> Html {
    let body = html! {
        p { a href={ "/app/sandboxes/" (found.id) } { "← " (display_name(found)) } }
        h1 { code { (shown.process.command) } }
        p { (process_state(&shown.process)) }
        div.output { @if shown.output.is_empty() { p.small { "No output yet." } } @else { pre { (shown.output) } } }
        p.row {
            a.button.quiet href="" { "Show new output" }
        }
        @if shown.process.running {
            form method="post" action={ "/app/sandboxes/" (found.id) "/processes/" (shown.process.id) "/stop" } {
                button.danger { "Stop" }
            }
        }
    };
    page("Background program · bloodbox", true, &body)
}

fn badge(state: SandboxState) -> Html {
    let state = state.as_str();
    html! { span class={ "badge " (state) } { (state) } }
}

fn display_name(sandbox: &Sandbox) -> &str {
    name_or_id(&sandbox.name, &sandbox.id)
}

fn name_or_id<'a>(name: &'a str, id: &'a str) -> &'a str {
    if name.is_empty() {
        &id[..id.len().min(8)]
    } else {
        name
    }
}

/// `2026-12-28T09:30:00Z` as `2026-12-28 09:30 UTC`.
fn time(timestamp: &str) -> Html {
    let short = timestamp.get(..16).unwrap_or(timestamp).replace('T', " ");
    html! {
        @if timestamp.is_empty() { "never" } @else { time datetime=(timestamp) { (short) " UTC" } }
    }
}
