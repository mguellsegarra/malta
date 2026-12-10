use std::collections::{BTreeSet, VecDeque};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use qrcode::{QrCode, render::unicode::Dense1x2};
use serde_json::{Value, json};
use tempfile::{Builder, NamedTempFile};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;

use crate::delta::{Delta, Message, MessageResult};
use crate::matrix::{self, Event, MEDIA_LIMIT, Matrix, Media, Room, Sync, text_field};
use crate::state::{Close, Owner, Peer, Profile, Route, Store};

const HELP: &str = "/help — show commands\n\
    /users [search] — list known Matrix contacts or search the directory\n\
    /rooms — list joined Matrix rooms\n\
    /invites — list pending Matrix invitations\n\
    /accept <room ID> — accept a Matrix invitation\n\
    /chats — list bridged conversations and their numbers\n\
    /open @user:server — open a Matrix direct chat\n\
    /open !room — bridge a joined Matrix room\n\
    /join #room:server — join and bridge a Matrix room by ID or alias\n\
    /invite <number> — resend or finish setting up a Chatmail invitation\n\
    /close <number> — stop bridging and remove the local Chatmail profile\n\
    /leave <number> — leave the Matrix room and remove the local Chatmail profile";

const TERMINAL_HELP: &str = "/control — show the main Delta Chat invitation\n/quit — stop Malta";
const POLL_INTERVAL: Duration = Duration::from_secs(3);

struct Repl {
    lines: mpsc::Receiver<io::Result<String>>,
    terminal: bool,
}

impl Repl {
    fn start() -> Self {
        let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
        let (input, lines) = mpsc::channel(16);
        // Keep blocking terminal reads outside the Tokio runtime so signals can stop the daemon.
        std::thread::spawn(move || {
            for line in io::stdin().lock().lines() {
                if input.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        Self { lines, terminal }
    }

    fn prompt(&self) -> Result<()> {
        if self.terminal {
            print!("malta> ");
            io::stdout().flush()?;
        }
        Ok(())
    }
}

pub struct Bridge {
    matrix: Matrix,
    delta: Delta,
    store: Store,
    dir: PathBuf,
}

impl Bridge {
    pub fn new(matrix: Matrix, delta: Delta, store: Store, dir: PathBuf) -> Self {
        Self {
            matrix,
            delta,
            store,
            dir,
        }
    }

    pub async fn run(mut self, interactive: bool) -> Result<()> {
        let result = tokio::select! {
            result = self.serve(interactive) => result,
            result = shutdown_signal() => result,
        };
        self.delta.shutdown().await;
        result
    }

    async fn serve(&mut self, interactive: bool) -> Result<()> {
        self.initialize().await?;
        eprintln!("Malta is running for {}.", self.matrix.user);
        let mut repl = interactive.then(Repl::start);
        if let Some(repl) = &repl {
            println!("Type /help for commands.");
            repl.prompt()?;
        }
        let mut tick = tokio::time::interval(POLL_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut profiles = Instant::now();
        let mut sync_tasks = JoinSet::new();
        let mut sync_scope = Vec::new();
        let mut next_sync = Instant::now();
        let mut retry_delay = POLL_INTERVAL;
        loop {
            let scope: Vec<_> = self
                .store
                .state
                .routes
                .values()
                .filter(|route| route.closing.is_none())
                .map(|route| (route.shortcut, route.room.clone()))
                .collect();
            if scope != sync_scope {
                sync_tasks.abort_all();
                sync_scope = scope;
                next_sync = Instant::now();
            }
            if sync_tasks.is_empty() && Instant::now() >= next_sync {
                let scope = sync_scope.clone();
                let matrix = self.matrix.clone();
                let since = self.store.state.since.clone();
                sync_tasks.spawn(async move {
                    let rooms: Vec<_> = scope.iter().map(|(_, room)| room.as_str()).collect();
                    let result = matrix.sync(since.as_deref(), &rooms).await;
                    (scope, result)
                });
            }
            let line = tokio::select! {
                Some(reply) = sync_tasks.join_next() => {
                    match reply {
                        Ok((scope, result)) if scope == sync_scope => {
                            let result = result.and_then(|sync| self.apply_matrix_sync(sync));
                            let delay = if result.is_ok() {
                                retry_delay = POLL_INTERVAL;
                                POLL_INTERVAL
                            } else {
                                let delay = retry_delay;
                                retry_delay = (retry_delay * 2).min(Duration::from_secs(60));
                                delay
                            };
                            self.report(&format!("Matrix sync failed (retry in {}s)", delay.as_secs()), result)?;
                            next_sync = Instant::now() + delay;
                        }
                        Ok(_) => {}
                        Err(err) if err.is_cancelled() => {}
                        Err(err) => return Err(err.into()),
                    }
                    continue;
                }
                _ = tick.tick() => {
                    let refresh = profiles.elapsed() >= Duration::from_secs(60);
                    self.tick(refresh).await?;
                    if refresh {
                        profiles = Instant::now();
                    }
                    continue;
                }
                line = async {
                    match &mut repl {
                        Some(repl) => repl.lines.recv().await,
                        None => std::future::pending().await,
                    }
                } => line,
            };
            let Some(line) = line else {
                return Ok(());
            };
            let line = line?;
            if !self.terminal_command(line.trim()).await? {
                return Ok(());
            }
            if let Some(repl) = &repl {
                repl.prompt()?;
            }
        }
    }

    async fn tick(&mut self, refresh: bool) -> Result<()> {
        let result = self.accept_delta_invites().await;
        self.report("Delta invites", result)?;
        if let Some(control) = self.store.state.control
            && self.store.state.owner.is_some()
        {
            let result = self.poll_account(control, None).await;
            self.report("control chat", result)?;
        }
        let shortcuts: Vec<u32> = self.store.state.routes.keys().copied().collect();
        for shortcut in shortcuts {
            let route = &self.store.state.routes[&shortcut];
            let result = if route.closing.is_some() {
                self.finish_close(shortcut).await
            } else if let Some(account) = route.account {
                self.poll_account(account, Some(shortcut)).await
            } else {
                Ok(())
            };
            self.report(&format!("chat {shortcut}"), result)?;
        }

        let shortcuts: Vec<u32> = self.store.state.routes.keys().copied().collect();
        for shortcut in shortcuts {
            let result = self.deliver_matrix(shortcut, refresh).await;
            self.report(&format!("Matrix chat {shortcut}"), result)?;
        }
        Ok(())
    }

    async fn terminal_command(&mut self, line: &str) -> Result<bool> {
        if line.is_empty() {
            return Ok(true);
        }
        let command = line.strip_prefix('/').unwrap_or(line);
        match command {
            "quit" | "exit" => return Ok(false),
            "help" => println!("{HELP}\n{TERMINAL_HELP}"),
            "control" => {
                let result = self.show_control_invite().await;
                self.report("control invitation", result)?;
            }
            _ => match self.command(&format!("/{command}")).await {
                Ok(reply) => {
                    // Matrix labels are remote data. Strip terminal control characters.
                    let printable: String = reply
                        .chars()
                        .filter(|c| !c.is_control() || *c == '\n')
                        .collect();
                    println!("{printable}");
                }
                Err(err) => self.report("command failed", Err(err))?,
            },
        }
        Ok(true)
    }

    fn report(&mut self, action: &str, result: Result<()>) -> Result<()> {
        if let Err(error) = result {
            eprintln!("{action}: {error:#}");
        }
        self.store.check()?;
        self.delta.check_alive()
    }

    async fn initialize(&mut self) -> Result<()> {
        let existing: Vec<u32> = self.delta.call("get_all_account_ids", json!([])).await?;
        if let Some(control) = self.store.state.control {
            ensure!(
                existing.contains(&control),
                "the local control profile is missing from the Delta account store"
            );
        }
        let mut known: BTreeSet<u32> = self.store.state.control.into_iter().collect();
        known.extend(
            self.store
                .state
                .routes
                .values()
                .filter_map(|route| route.account),
        );
        // Recover accounts allocated just before an interrupted state write.
        for id in existing {
            if !known.contains(&id) {
                self.delta.call::<()>("remove_account", json!([id])).await?;
            }
        }
        self.delta
            .call("start_io_for_all_accounts", json!([]))
            .await
    }

    async fn show_control_invite(&mut self) -> Result<()> {
        if self.store.state.owner.is_some() {
            println!("The main chat already has an owner. Use /invite to open a linked chat.");
            return Ok(());
        }
        let account = if let Some(account) = self.store.state.control {
            account
        } else {
            let account = self.delta.call("add_account", json!([])).await?;
            self.store.state.control = Some(account);
            self.store.save()?;
            account
        };
        self.prepare_account(account, Some("Malta")).await?;
        let qr = self.delta.qr(account).await?;
        let art = QrCode::new(&qr)?.render::<Dense1x2>().build();
        let terminal = io::stdout().is_terminal();
        println!("Scan this SecureJoin QR from Delta Chat to claim the main chat.");
        for line in art.lines() {
            if terminal {
                println!("\x1b[30;47m{line}\x1b[0m");
            } else {
                println!("{line}");
            }
        }
        println!("{qr}");
        Ok(())
    }

    async fn accept_delta_invites(&mut self) -> Result<()> {
        for (account, chat, contact) in self.delta.invites().await? {
            let peer = Peer { chat, contact };
            if Some(account) == self.store.state.control {
                if self.store.state.owner.is_some() {
                    continue;
                }
                let Some(key) = self.delta.profile_key(account, contact).await? else {
                    continue;
                };
                if !self.delta.accept_peer(account, chat, contact).await? {
                    continue;
                }
                self.store.state.owner = Some(Owner { peer, key });
                self.store.save()?;
                eprintln!("The main Delta Chat is paired.");
                let reply = format!("Paired with {}.\n\n{HELP}", self.matrix.user);
                let result = self.delta.send(account, chat, json!({"text": reply})).await;
                self.report("control welcome message", result)?;
                continue;
            }

            let route = self.store.state.routes.values().find(|route| {
                route.account == Some(account) && route.peer.is_none() && route.closing.is_none()
            });
            if let Some(route) = route {
                let shortcut = route.shortcut;
                if self.link_owner(shortcut, account, peer).await? {
                    let result = self
                        .delta
                        .send(
                            account,
                            chat,
                            json!({
                                "text": "Linked. Messages you send here will be posted to Matrix."
                            }),
                        )
                        .await;
                    self.report("chat welcome message", result)?;
                }
            }
        }
        Ok(())
    }

    async fn link_owner(&mut self, shortcut: u32, account: u32, peer: Peer) -> Result<bool> {
        let Some(owner) = &self.store.state.owner else {
            return Ok(false);
        };
        let key = self.delta.profile_key(account, peer.contact).await?;
        if key.as_deref() != Some(owner.key.as_str())
            || !self
                .delta
                .accept_peer(account, peer.chat, peer.contact)
                .await?
        {
            return Ok(false);
        }
        self.store
            .state
            .routes
            .get_mut(&shortcut)
            .context("chat missing")?
            .peer = Some(peer);
        self.store.save()?;
        Ok(true)
    }

    async fn prepare_account(&mut self, account: u32, name: Option<&str>) -> Result<()> {
        let configured: bool = self.delta.call("is_configured", json!([account])).await?;
        if !configured {
            if let Some(name) = name {
                self.delta
                    .config(account, "displayname", Some(name))
                    .await?;
            }
            self.delta
                .configure(account, &self.store.state.chatmail_domain)
                .await?;
        }
        Ok(())
    }

    async fn poll_account(&mut self, account: u32, shortcut: Option<u32>) -> Result<()> {
        for (id, result) in self.delta.messages(account).await? {
            match result {
                MessageResult::Message(message) => {
                    ensure!(id == message.id, "Delta RPC returned the wrong message ID");
                    let peer = match shortcut {
                        Some(key) => self.store.state.routes[&key].peer,
                        None => self.store.state.owner.as_ref().map(|owner| owner.peer),
                    };
                    let expected = match peer {
                        Some(peer) => is_peer(peer, &message),
                        None => shortcut.is_some() && message.view_type == "Text",
                    };
                    if expected && message.from_id > 9 && !message.is_info {
                        if message.download_state == "InProgress" {
                            break;
                        }
                        if message.download_state == "Available" {
                            self.delta
                                .call::<()>("download_full_message", json!([account, id]))
                                .await?;
                            break;
                        }
                        if message.download_state == "Done" && message.show_padlock {
                            match shortcut {
                                Some(key) => self.handle_delta(key, account, &message).await?,
                                None => self.handle_control(account, &message).await?,
                            }
                        }
                    }
                }
                MessageResult::LoadingError { error } if error == "Message does not exist" => {}
                MessageResult::LoadingError { error } => bail!("load Delta message {id}: {error}"),
            }
            self.delta
                .config(account, "last_msg_id", Some(&id.to_string()))
                .await?;
        }
        Ok(())
    }

    async fn handle_control(&mut self, account: u32, message: &Message) -> Result<()> {
        if message.view_type != "Text" {
            return Ok(());
        }
        let reply = match self.command(&message.text).await {
            Ok(reply) => reply,
            Err(err) => {
                self.report("control command failed", Err(err))?;
                "The command failed. Check Malta’s terminal output and try again.".to_owned()
            }
        };
        self.delta
            .send(account, message.chat_id, json!({"text": reply}))
            .await
    }

    async fn command(&mut self, text: &str) -> Result<String> {
        let text = text.trim();
        let (command, arg) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(command, arg)| (command, arg.trim()));
        match command {
            "/help" => Ok(HELP.to_owned()),
            "/invites" => {
                let invites = self.matrix.invitations().await?;
                Ok(list_or(
                    invites.into_iter().map(|(id, name)| match name {
                        Some(name) => format!("{name}  {id}"),
                        None => id,
                    }),
                    "No pending Matrix invitations.",
                ))
            }
            "/accept" if room_id(arg) => {
                if !self.matrix.invitations().await?.contains_key(arg) {
                    return Ok("Find a pending Matrix invitation with /invites.".to_owned());
                }
                let room = self.matrix.join(arg).await?;
                Ok(format!(
                    "Accepted the Matrix invitation to {room}. Use /open {room} to bridge it."
                ))
            }
            "/accept" => Ok("Use /accept <room ID> with a room from /invites.".to_owned()),
            "/users" if !arg.is_empty() => {
                let users = self.matrix.search(arg).await?;
                Ok(list_or(
                    users.into_iter().map(|(id, name)| format!("{name}  {id}")),
                    "No Matrix users matched that search.",
                ))
            }
            "/users" => {
                let direct = self.matrix.direct_rooms().await?;
                Ok(list_or(
                    direct.into_keys(),
                    "No known Matrix contacts. Use /users <name> to search.",
                ))
            }
            "/rooms" => {
                let mut rooms = self.matrix.joined_rooms().await?;
                rooms.sort();
                let mut names = Vec::new();
                // Bound the command response for accounts joined to many rooms.
                for id in rooms.iter().take(30) {
                    let room = self.matrix.room(id).await?;
                    let encrypted = if room.encrypted { " (encrypted)" } else { "" };
                    names.push(format!("{}  {id}{encrypted}", room.profile.name));
                }
                if rooms.len() > names.len() {
                    names.push(format!(
                        "Showing 30 of {} rooms. Use /open with the room ID from Matrix.",
                        rooms.len()
                    ));
                }
                Ok(list_or(names.into_iter(), "No joined Matrix rooms."))
            }
            "/chats" => Ok(list_or(
                self.store.state.routes.values().map(|route| {
                    let name = route
                        .profile
                        .as_ref()
                        .map_or(route.room.as_str(), |profile| profile.name.as_str());
                    let status = if route.closing.is_some() {
                        "closing"
                    } else if route.peer.is_some() {
                        "linked"
                    } else {
                        "waiting for setup"
                    };
                    format!("{}  {name}  ({status})", route.shortcut)
                }),
                "No bridged chats. Use /open to start one.",
            )),
            "/open" if matrix_id(arg, '@') && arg != self.matrix.user => {
                let room = self.direct_room(arg).await?;
                self.open(&room, Some(arg)).await
            }
            "/open" if room_id(arg) => self.open(arg, None).await,
            "/open" => Ok("Use /open @user:server or /open <room ID>.".to_owned()),
            "/join" if matrix_id(arg, '#') || room_id(arg) => {
                let room = self.matrix.join(arg).await?;
                self.open(&room, None).await
            }
            "/join" => Ok("Use /join #room:server or /join <room ID>.".to_owned()),
            "/invite" | "/close" | "/leave" => {
                let Some(shortcut) = arg
                    .parse::<u32>()
                    .ok()
                    .filter(|key| self.store.state.routes.contains_key(key))
                else {
                    return Ok("Use a chat number from /chats.".to_owned());
                };
                if command == "/invite" {
                    return self.invite(shortcut).await;
                }
                let route = self
                    .store
                    .state
                    .routes
                    .get_mut(&shortcut)
                    .context("chat missing")?;
                route.closing = Some(if command == "/leave" {
                    Close::Leave
                } else {
                    Close::Local
                });
                self.store.save()?;
                self.finish_close(shortcut).await?;
                if command == "/leave" {
                    Ok(format!("Left Matrix room and closed chat {shortcut}."))
                } else {
                    Ok(format!("Closed chat {shortcut}."))
                }
            }
            _ => Ok("Send /help for the list of Malta commands.".to_owned()),
        }
    }

    async fn direct_room(&mut self, user: &str) -> Result<String> {
        for route in self.store.state.routes.values() {
            if route.closing.is_none() && route.direct_user.as_deref() == Some(user) {
                return Ok(route.room.clone());
            }
        }
        let direct = self.matrix.direct_rooms().await?;
        for room in direct.get(user).into_iter().flatten() {
            match self.matrix.room(room).await {
                Ok(info) if info.allows(&self.matrix.user, Some(user)) => {
                    return Ok(room.clone());
                }
                Ok(_) => {}
                Err(err) if matrix::missing(&err) || matrix::forbidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        if let Some(localpart) = self.store.state.dm_aliases.get(user) {
            let alias = self.matrix.local_alias(localpart)?;
            match self.matrix.resolve(&alias).await {
                Ok(room) => match self.matrix.room(&room).await {
                    Ok(info) if info.allows(&self.matrix.user, Some(user)) => {
                        self.matrix.record_direct(&room, user).await?;
                        return Ok(room);
                    }
                    Ok(info) if info.can_resume_direct_invite(&self.matrix.user, user) => {
                        self.matrix.invite_direct(&room, user).await?;
                        self.matrix.record_direct(&room, user).await?;
                        return Ok(room);
                    }
                    Ok(_) => {}
                    Err(err) if matrix::missing(&err) || matrix::forbidden(&err) => {}
                    Err(err) => return Err(err),
                },
                Err(err) if matrix::missing(&err) => {
                    return self.create_direct(localpart, user).await;
                }
                Err(err) => return Err(err),
            }
        }
        let localpart = format!("malta-{}", Uuid::new_v4().simple());
        self.store
            .state
            .dm_aliases
            .insert(user.to_owned(), localpart.clone());
        self.store.save()?;
        self.create_direct(&localpart, user).await
    }

    async fn create_direct(&self, alias_localpart: &str, user: &str) -> Result<String> {
        let room = match self.matrix.create_direct(alias_localpart).await {
            Ok(room) => room,
            Err(err) if matrix::creation_may_have_succeeded(&err) => {
                let alias = self.matrix.local_alias(alias_localpart)?;
                let Ok(room) = self.matrix.resolve(&alias).await else {
                    return Err(err)
                        .context("retry /open to resume with the same Matrix room alias");
                };
                let info = self.matrix.room(&room).await?;
                if info.allows(&self.matrix.user, Some(user)) {
                    self.matrix.record_direct(&room, user).await?;
                    return Ok(room);
                }
                ensure!(
                    info.can_resume_direct_invite(&self.matrix.user, user),
                    "the saved Matrix room is unsuitable for a private direct invite"
                );
                room
            }
            Err(err) => return Err(err),
        };
        self.matrix.invite_direct(&room, user).await?;
        self.matrix.record_direct(&room, user).await?;
        Ok(room)
    }

    async fn open(&mut self, room_id: &str, direct_user: Option<&str>) -> Result<String> {
        let room = match self.matrix.room(room_id).await {
            Ok(room) => room,
            Err(err) if matrix::missing(&err) || matrix::forbidden(&err) => {
                return Ok(
                    "That Matrix room is unavailable. Join it before opening a bridge.".to_owned(),
                );
            }
            Err(err) => return Err(err),
        };
        if !room.allows(&self.matrix.user, direct_user) {
            return Ok(
                "This Matrix room is encrypted or has additional participants in a direct chat."
                    .to_owned(),
            );
        }
        if let Some(route) = self
            .store
            .state
            .routes
            .values()
            .find(|route| route.room == room_id)
        {
            return self.invite(route.shortcut).await;
        }
        let shortcut = self.store.state.next_shortcut;
        self.store.state.next_shortcut = shortcut.checked_add(1).context("chat number overflow")?;
        self.store.state.routes.insert(
            shortcut,
            Route {
                shortcut,
                room: room_id.to_owned(),
                direct_user: direct_user.map(str::to_owned),
                account: None,
                peer: None,
                profile: None,
                closing: None,
                pending: VecDeque::new(),
                matrix_echoes: VecDeque::new(),
            },
        );
        self.store.save()?;
        self.invite(shortcut).await
    }

    async fn invite(&mut self, shortcut: u32) -> Result<String> {
        let route = &self.store.state.routes[&shortcut];
        if route.closing.is_some() {
            return Ok(format!("Chat {shortcut} is closing."));
        }
        if route.peer.is_some() {
            return Ok(format!("Chat {shortcut} is already linked."));
        }
        if self.store.state.owner.is_none() {
            return Ok(format!(
                "Chat {shortcut} is ready for setup. Claim the main chat with /control, then use /invite {shortcut}."
            ));
        }
        let room = self.matrix.room(&route.room).await?;
        if !room.allows(&self.matrix.user, route.direct_user.as_deref()) {
            return Ok(
                "This room can no longer be bridged. Use /chats to find and close it.".to_owned(),
            );
        }
        let account = if let Some(id) = route.account {
            id
        } else {
            let id = self.delta.call("add_account", json!([])).await?;
            self.store
                .state
                .routes
                .get_mut(&shortcut)
                .context("chat missing")?
                .account = Some(id);
            self.store.save()?;
            id
        };
        self.prepare_account(account, None).await?;
        let profile_result = self.refresh_profile(shortcut, account, &room).await;
        let route = &self.store.state.routes[&shortcut];
        let name = route.profile.as_ref().map_or_else(
            || {
                route
                    .direct_user
                    .as_deref()
                    .map_or(room.profile.name.as_str(), |user| room.sender_name(user))
            },
            |profile| profile.name.as_str(),
        );
        if let Err(err) = profile_result {
            if !matrix::gateway_failed(&err) {
                return Err(err);
            }
            eprintln!("Could not refresh the Matrix profile for chat {shortcut}. {err:#}");
            if route.profile.is_none() {
                self.delta
                    .config(account, "displayname", Some(name))
                    .await?;
            }
        }
        let qr = self.delta.qr(account).await?;
        Ok(format!(
            "Chat {shortcut} — {}\n\nOpen this invitation in the Delta Chat profile that owns the main chat:\n{qr}",
            name
        ))
    }

    async fn refresh_profile(&mut self, shortcut: u32, account: u32, room: &Room) -> Result<()> {
        let route = &self.store.state.routes[&shortcut];
        let profile = match &route.direct_user {
            Some(user) => self.matrix.profile(user).await?,
            None => room.profile.clone(),
        };
        if route.profile.as_ref() == Some(&profile) {
            return Ok(());
        }
        let previous = route.profile.clone();
        self.apply_profile(account, &profile, previous.as_ref())
            .await?;
        self.store
            .state
            .routes
            .get_mut(&shortcut)
            .context("chat missing")?
            .profile = Some(profile);
        self.store.save()
    }

    async fn apply_profile(
        &mut self,
        account: u32,
        profile: &Profile,
        previous: Option<&Profile>,
    ) -> Result<()> {
        if previous.is_none_or(|old| old.name != profile.name) {
            self.delta
                .config(account, "displayname", Some(&profile.name))
                .await?;
        }
        if previous.is_none_or(|old| old.avatar != profile.avatar) {
            let avatar = match &profile.avatar {
                Some(uri) => self
                    .matrix
                    .download(uri)
                    .await
                    .context("download Matrix profile avatar")?,
                None => None,
            };
            let file = avatar
                .filter(|file| file.mime.starts_with("image/"))
                .map(|file| {
                    let name = match file.mime.split(';').next().unwrap_or_default() {
                        "image/png" => "avatar.png",
                        "image/gif" => "avatar.gif",
                        "image/webp" => "avatar.webp",
                        _ => "avatar.jpg",
                    };
                    self.temp_file(&file.bytes, name)
                })
                .transpose()?;
            let path = file.as_ref().and_then(|file| file.path().to_str());
            self.delta.config(account, "selfavatar", path).await?;
        }
        Ok(())
    }

    async fn finish_close(&mut self, shortcut: u32) -> Result<()> {
        let route = &self.store.state.routes[&shortcut];
        if matches!(route.closing, Some(Close::Leave))
            && let Err(err) = self.matrix.leave(&route.room).await
        {
            let not_joined = matrix::missing(&err) || matrix::forbidden(&err);
            if !not_joined || self.matrix.joined_rooms().await?.contains(&route.room) {
                return Err(err);
            }
        }
        if let Some(account) = route.account {
            let existing: Vec<u32> = self.delta.call("get_all_account_ids", json!([])).await?;
            if existing.contains(&account) {
                self.delta
                    .call::<()>("remove_account", json!([account]))
                    .await?;
            }
        }
        self.store.state.routes.remove(&shortcut);
        self.store.save()
    }

    async fn handle_delta(&mut self, shortcut: u32, account: u32, message: &Message) -> Result<()> {
        let peer = Peer {
            chat: message.chat_id,
            contact: message.from_id,
        };
        if self.store.state.routes[&shortcut].peer.is_none()
            && !self.link_owner(shortcut, account, peer).await?
        {
            return Ok(());
        }
        let route = &self.store.state.routes[&shortcut];
        let room_id = route.room.clone();
        let room = self.matrix.room(&room_id).await?;
        if !room.allows(&self.matrix.user, route.direct_user.as_deref()) {
            return self.delta.send(account, peer.chat, json!({
                "text": "Malta could not post this message because the Matrix room is encrypted or no longer a private direct chat."
            })).await;
        }
        let content = self.delta_content(message).await?;
        let txn = format!("{}{account}-{}", self.txn_prefix(), message.id);
        let id =
            match self.matrix.send(&room_id, &txn, &content).await {
                Err(err) if matrix::forbidden(&err) => {
                    return self.delta.send(account, peer.chat, json!({
                    "text": "The Matrix room does not allow this account to post messages."
                })).await;
                }
                result => result?,
            };
        let echoes = &mut self
            .store
            .state
            .routes
            .get_mut(&shortcut)
            .context("chat missing")?
            .matrix_echoes;
        if !echoes.contains(&id) {
            echoes.push_back(id);
            if echoes.len() > 256 {
                echoes.pop_front();
            }
            self.store.save()?;
        }
        Ok(())
    }

    fn txn_prefix(&self) -> String {
        format!("malta-{}-", self.store.state.instance.simple())
    }

    async fn delta_content(&self, message: &Message) -> Result<Value> {
        if let Some(path) = &message.file {
            let fallback = if message.text.is_empty() {
                "[Attachment unavailable]"
            } else {
                &message.text
            };
            let file = match tokio::fs::File::open(path).await {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(json!({"msgtype": "m.text", "body": fallback}));
                }
                Err(err) => return Err(err.into()),
            };
            let mut bytes = Vec::new();
            file.take(MEDIA_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() > MEDIA_LIMIT {
                return Ok(
                    json!({"msgtype": "m.text", "body": format!("{fallback}\n[Attachment exceeds Malta’s 20 MiB limit]")}),
                );
            }
            let name = message.file_name.as_deref().unwrap_or("attachment");
            let mime = message
                .file_mime
                .as_deref()
                .unwrap_or("application/octet-stream");
            let kind = match mime.split_once('/').map(|(kind, _)| kind) {
                Some("image") => "m.image",
                Some("video") => "m.video",
                Some("audio") => "m.audio",
                _ => "m.file",
            };
            let size = bytes.len();
            let body = if message.text.is_empty() {
                name
            } else {
                &message.text
            };
            let Some(url) = self
                .matrix
                .upload(
                    Media {
                        bytes,
                        mime: mime.to_owned(),
                    },
                    name,
                )
                .await?
            else {
                return Ok(json!({
                    "msgtype": "m.text",
                    "body": format!("{body}\n[The Matrix homeserver rejected the attachment]")
                }));
            };
            return Ok(json!({
                "msgtype": kind, "body": body, "filename": name,
                "url": url, "info": {"mimetype": mime, "size": size}
            }));
        }
        let body = if message.text.is_empty() {
            "[Unsupported Delta Chat message]"
        } else {
            &message.text
        };
        Ok(json!({"msgtype": "m.text", "body": body}))
    }

    fn apply_matrix_sync(&mut self, mut sync: Sync) -> Result<()> {
        if self.store.state.since.as_ref() == Some(&sync.next_batch) {
            return Ok(());
        }
        let mut batches = Vec::new();
        let prefix = self.txn_prefix();
        if self.store.state.since.is_some() {
            for (&shortcut, route) in &self.store.state.routes {
                if route.closing.is_some() {
                    continue;
                }
                if sync.rooms.leave.contains_key(&route.room) {
                    batches.push((shortcut, None));
                    continue;
                }
                let Some(join) = sync.rooms.join.remove(&route.room) else {
                    continue;
                };
                let mut events = join.timeline.events;
                let mut seen: BTreeSet<String> = route
                    .pending
                    .iter()
                    .map(|event| event.event_id.clone())
                    .collect();
                for event in events
                    .iter()
                    .filter(|event| route.matrix_echoes.contains(&event.event_id))
                {
                    seen.insert(event.event_id.clone());
                }
                events.retain(|event| {
                    let sent_here = event.sender == self.matrix.user
                        && text_field(&event.unsigned, "transaction_id")
                            .is_some_and(|txn| txn.starts_with(&prefix));
                    !sent_here && seen.insert(event.event_id.clone())
                });
                batches.push((shortcut, Some(events)));
            }
        }
        for (key, events) in batches {
            let route = self
                .store
                .state
                .routes
                .get_mut(&key)
                .context("chat missing")?;
            if let Some(events) = events {
                route.pending.extend(events);
            } else {
                route.closing = Some(Close::Local);
            }
        }
        self.store.state.since = Some(sync.next_batch);
        self.store.save()
    }

    async fn deliver_matrix(&mut self, shortcut: u32, refresh: bool) -> Result<()> {
        let route = &self.store.state.routes[&shortcut];
        let Some(account) = route.account else {
            return Ok(());
        };
        if route.closing.is_some()
            || (!refresh && (route.pending.is_empty() || route.peer.is_none()))
        {
            return Ok(());
        }
        let room = self.matrix.room(&route.room).await?;
        if !room.allows(&self.matrix.user, route.direct_user.as_deref()) {
            bail!("bridging paused because room encryption or membership changed");
        }
        let peer = route.peer;
        if refresh {
            let result = self.refresh_profile(shortcut, account, &room).await;
            self.report("sync Chatmail profile", result)?;
        }
        if let Some(peer) = peer {
            for _ in 0..50 {
                let route = &self.store.state.routes[&shortcut];
                let Some(event) = route.pending.front().cloned() else {
                    break;
                };
                let sender = if event.sender == self.matrix.user {
                    Some("You on Matrix")
                } else {
                    route
                        .direct_user
                        .is_none()
                        .then(|| room.sender_name(&event.sender))
                };
                self.send_delta_event(account, peer.chat, &event, sender)
                    .await?;
                self.store
                    .state
                    .routes
                    .get_mut(&shortcut)
                    .context("chat missing")?
                    .pending
                    .pop_front();
                self.store.save()?;
            }
        }
        Ok(())
    }

    async fn send_delta_event(
        &mut self,
        account: u32,
        chat: u32,
        event: &Event,
        sender: Option<&str>,
    ) -> Result<()> {
        let content = &event.content;
        if content["m.relates_to"]["rel_type"] == "m.replace" {
            return Ok(());
        }
        let kind = text_field(content, "msgtype");
        let body = content
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let prefix = sender.map_or_else(String::new, |name| format!("{name}: "));
        let text = format!("{prefix}{body}");
        match kind {
            Some("m.text" | "m.notice" | "m.emote") if !body.is_empty() => {
                self.delta
                    .send(account, chat, json!({"text": text}))
                    .await?;
            }
            Some("m.image" | "m.video" | "m.audio" | "m.file") => {
                let file = match text_field(content, "url") {
                    Some(url) => self.matrix.download(url).await?,
                    None => None,
                };
                if let Some(file) = file {
                    let name = text_field(content, "filename").unwrap_or(body);
                    let name = if name.is_empty() { "attachment" } else { name };
                    let view = match kind {
                        Some("m.image") if file.mime.starts_with("image/") => "Image",
                        Some("m.video") if file.mime.starts_with("video/") => "Video",
                        Some("m.audio") if file.mime.starts_with("audio/") => "Audio",
                        _ => "File",
                    };
                    let file = self.temp_file(&file.bytes, name)?;
                    let caption = if body == name {
                        sender.unwrap_or_default().to_owned()
                    } else {
                        text
                    };
                    self.delta.send(account, chat, json!({
                        "text": caption, "file": file.path(), "filename": name, "viewtype": view
                    })).await?;
                } else {
                    let notice =
                        format!("{text}\n[Matrix attachment unavailable or larger than 20 MiB]");
                    self.delta
                        .send(account, chat, json!({"text": notice.trim()}))
                        .await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn temp_file(&self, bytes: &[u8], name: &str) -> Result<NamedTempFile> {
        let extension = name
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .filter(|ext| ext.len() <= 10 && ext.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        let suffix = extension.map_or_else(String::new, |ext| format!(".{ext}"));
        let mut file = Builder::new()
            .prefix("media-")
            .suffix(&suffix)
            .tempfile_in(&self.dir)?;
        file.write_all(bytes)?;
        Ok(file)
    }
}

fn is_peer(peer: Peer, message: &Message) -> bool {
    peer.chat == message.chat_id && peer.contact == message.from_id
}

fn room_id(value: &str) -> bool {
    value.strip_prefix('!').is_some_and(|id| !id.is_empty())
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn matrix_id(value: &str, sigil: char) -> bool {
    value
        .strip_prefix(sigil)
        .and_then(|id| id.split_once(':'))
        .is_some_and(|(local, server)| !local.is_empty() && !server.is_empty())
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn list_or(lines: impl Iterator<Item = String>, empty: &str) -> String {
    let list: Vec<String> = lines.collect();
    if list.is_empty() {
        empty.to_owned()
    } else {
        list.join("\n")
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
