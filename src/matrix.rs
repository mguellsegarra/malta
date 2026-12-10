use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::Profile;

const CLIENT: &[&str] = &["_matrix", "client", "v3"];
const ROOM_EVENT_TYPES: &[&str] = &["m.room.message", "m.reaction", "m.room.redaction"];
pub const MEDIA_LIMIT: usize = 20 * 1024 * 1024;

#[derive(Clone)]
pub struct Matrix {
    client: Client,
    base: Url,
    token: String,
    pub user: String,
}

struct MatrixError {
    status: StatusCode,
    code: Option<String>,
}

impl fmt::Display for MatrixError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "Matrix HTTP {}", self.status)?;
        if let Some(code) = &self.code {
            write!(out, " ({code})")?;
        }
        Ok(())
    }
}

impl fmt::Debug for MatrixError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, out)
    }
}

impl std::error::Error for MatrixError {}

fn response_status(error: &anyhow::Error) -> Option<StatusCode> {
    error
        .downcast_ref::<MatrixError>()
        .map(|error| error.status)
}

fn unavailable_media(error: &anyhow::Error) -> bool {
    response_status(error).is_some_and(|status| {
        status.is_redirection()
            || matches!(
                status,
                StatusCode::NOT_FOUND
                    | StatusCode::FORBIDDEN
                    | StatusCode::BAD_REQUEST
                    | StatusCode::PAYLOAD_TOO_LARGE
                    | StatusCode::UNSUPPORTED_MEDIA_TYPE
                    | StatusCode::GONE
            )
    })
}

pub fn missing(error: &anyhow::Error) -> bool {
    response_status(error) == Some(StatusCode::NOT_FOUND)
}

pub fn forbidden(error: &anyhow::Error) -> bool {
    response_status(error) == Some(StatusCode::FORBIDDEN)
}

pub fn gateway_failed(error: &anyhow::Error) -> bool {
    matches!(
        response_status(error),
        Some(
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        )
    )
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Event {
    pub event_id: String,
    pub sender: String,
    #[serde(rename = "type", default = "message_event_type")]
    pub kind: String,
    #[serde(default)]
    pub redacts: Option<String>,
    #[serde(default)]
    pub content: Value,
    #[serde(default)]
    pub unsigned: Value,
}

fn message_event_type() -> String {
    "m.room.message".to_owned()
}

impl Event {
    pub fn reply_target(&self) -> Option<&str> {
        let relation = &self.content["m.relates_to"];
        if relation["rel_type"] == "m.thread" && relation["is_falling_back"] == true {
            return None;
        }
        text_field(&relation["m.in_reply_to"], "event_id")
    }

    pub fn annotation(&self) -> Option<(&str, &str)> {
        let relation = &self.content["m.relates_to"];
        if relation["rel_type"] != "m.annotation" {
            return None;
        }
        Some((
            text_field(relation, "event_id")?,
            text_field(relation, "key")?,
        ))
    }

    pub fn redacted_event(&self) -> Option<&str> {
        text_field(&self.content, "redacts").or(self.redacts.as_deref())
    }
}

pub fn strip_reply_fallback(body: &str) -> &str {
    // Older clients prefix the quoted block with an MXID, including for emotes.
    if !body.starts_with("> <@") && !body.starts_with("> * <@") {
        return body;
    }
    let mut remaining = body;
    while let Some((line, rest)) = remaining.split_once('\n') {
        if !line.starts_with("> ") {
            break;
        }
        remaining = rest;
    }
    remaining
        .strip_prefix("\r\n")
        .or_else(|| remaining.strip_prefix('\n'))
        .unwrap_or(body)
}

#[derive(Deserialize)]
pub struct Sync {
    pub next_batch: String,
    #[serde(default)]
    pub rooms: Rooms,
}

#[derive(Default, Deserialize)]
pub struct Rooms {
    #[serde(default)]
    pub join: BTreeMap<String, JoinedRoom>,
    #[serde(default)]
    pub leave: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
pub struct JoinedRoom {
    #[serde(default)]
    pub timeline: Timeline,
    #[serde(default)]
    pub ephemeral: Ephemeral,
}

#[derive(Default, Deserialize)]
pub struct Ephemeral {
    #[serde(default)]
    events: Vec<Value>,
}

impl Ephemeral {
    pub fn read_targets<'a>(
        &'a self,
        user: &'a str,
        direct: Option<&'a str>,
    ) -> impl Iterator<Item = &'a str> {
        self.events
            .iter()
            .filter(|event| event["type"] == "m.receipt")
            .filter_map(|event| event["content"].as_object())
            .flatten()
            .filter_map(move |(target, receipts)| {
                let readers = receipts["m.read"].as_object()?;
                readers
                    .iter()
                    .any(|(reader, receipt)| {
                        reader != user
                            && direct.is_none_or(|peer| peer == reader)
                            && receipt.is_object()
                            && receipt
                                .get("thread_id")
                                .is_none_or(|thread| thread == "main")
                    })
                    .then_some(target.as_str())
            })
    }
}

#[derive(Default, Deserialize)]
pub struct Timeline {
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub limited: bool,
    pub prev_batch: Option<String>,
}

#[derive(Deserialize)]
struct StateEvent {
    #[serde(rename = "type")]
    kind: String,
    state_key: String,
    content: Value,
}

pub struct Room {
    pub encrypted: bool,
    pub profile: Profile,
    canonical_alias: Option<String>,
    members: BTreeSet<String>,
    names: BTreeMap<String, String>,
}

impl Room {
    pub fn sender_name<'a>(&'a self, user: &'a str) -> &'a str {
        self.names.get(user).map_or(user, String::as_str)
    }

    pub fn allows(&self, user: &str, direct: Option<&str>) -> bool {
        !self.encrypted && direct.is_none_or(|peer| self.is_direct_between(user, peer))
    }

    pub fn is_direct_between(&self, user: &str, peer: &str) -> bool {
        self.members.len() == 2 && self.members.contains(user) && self.members.contains(peer)
    }

    pub fn has_alias(&self, alias: &str) -> bool {
        self.canonical_alias.as_deref() == Some(alias)
    }
}

#[derive(Deserialize)]
struct UserId {
    user_id: String,
}

#[derive(Deserialize)]
struct RoomId {
    room_id: String,
}

#[derive(Deserialize)]
struct UserProfile {
    displayname: Option<String>,
    avatar_url: Option<String>,
}

pub struct Media {
    pub bytes: Vec<u8>,
    pub mime: String,
}

pub fn text_field<'a>(content: &'a Value, key: &str) -> Option<&'a str> {
    content.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

impl Matrix {
    pub async fn connect(base: Url, token: String) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let mut matrix = Self {
            client,
            base,
            token,
            user: String::new(),
        };
        let response: UserId = matrix.get(&["account", "whoami"]).await?;
        matrix.user = response.user_id;
        Ok(matrix)
    }

    fn request(&self, method: Method, prefix: &[&str], path: &[&str]) -> RequestBuilder {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("validated homeserver URL")
            .pop_if_empty()
            .extend(prefix.iter().chain(path).copied());
        self.client.request(method, url).bearer_auth(&self.token)
    }

    async fn checked(request: RequestBuilder) -> Result<Response> {
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or_default();
        Err(MatrixError {
            status,
            code: text_field(&body, "errcode").map(str::to_owned),
        }
        .into())
    }

    async fn decode<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
        Ok(Self::checked(request)
            .await?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?)
    }

    async fn get<T: DeserializeOwned>(&self, path: &[&str]) -> Result<T> {
        let result = Self::decode(self.request(Method::GET, CLIENT, path)).await;
        if result.as_ref().is_err_and(gateway_failed) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            return Self::decode(self.request(Method::GET, CLIENT, path)).await;
        }
        result
    }

    async fn put<T: DeserializeOwned>(&self, path: &[&str], body: &Value) -> Result<T> {
        Self::decode(self.request(Method::PUT, CLIENT, path).json(body)).await
    }

    async fn post<T: DeserializeOwned>(&self, path: &[&str], body: &Value) -> Result<T> {
        Self::decode(self.request(Method::POST, CLIENT, path).json(body)).await
    }

    pub async fn joined_rooms(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Joined {
            joined_rooms: Vec<String>,
        }
        Ok(self.get::<Joined>(&["joined_rooms"]).await?.joined_rooms)
    }

    pub async fn invitations(&self) -> Result<BTreeMap<String, Option<String>>> {
        #[derive(Default, Deserialize)]
        struct InvitationState {
            #[serde(default)]
            events: Vec<StateEvent>,
        }
        #[derive(Deserialize)]
        struct Invitation {
            #[serde(default)]
            invite_state: InvitationState,
        }
        #[derive(Default, Deserialize)]
        struct InviteRooms {
            #[serde(default)]
            invite: BTreeMap<String, Invitation>,
        }
        #[derive(Deserialize)]
        struct InviteSync {
            #[serde(default)]
            rooms: InviteRooms,
        }
        let filter = json!({
            "presence": {"types": []},
            "account_data": {"types": []},
            "room": {
                "timeline": {"limit": 0, "types": []},
                "state": {"types": []},
                "ephemeral": {"types": ["m.receipt"]},
                "account_data": {"types": []}
            }
        })
        .to_string();
        let sync: InviteSync = Self::decode(self.request(Method::GET, CLIENT, &["sync"]).query(&[
            ("timeout", "0"),
            ("set_presence", "offline"),
            ("filter", &filter),
        ]))
        .await?;
        Ok(sync
            .rooms
            .invite
            .into_iter()
            .map(|(id, invite)| {
                let events = &invite.invite_state.events;
                let label = events
                    .iter()
                    .find(|event| event.kind == "m.room.name" && event.state_key.is_empty())
                    .and_then(|event| text_field(&event.content, "name"))
                    .or_else(|| {
                        events
                            .iter()
                            .find(|event| {
                                event.kind == "m.room.canonical_alias" && event.state_key.is_empty()
                            })
                            .and_then(|event| text_field(&event.content, "alias"))
                    });
                (id, label.map(str::to_owned))
            })
            .collect())
    }

    pub async fn search(&self, term: &str) -> Result<Vec<(String, String)>> {
        #[derive(Deserialize)]
        struct User {
            user_id: String,
            display_name: Option<String>,
        }
        #[derive(Deserialize)]
        struct Search {
            results: Vec<User>,
        }
        let result: Search = self
            .post(
                &["user_directory", "search"],
                &json!({
                    "search_term": term, "limit": 20
                }),
            )
            .await?;
        Ok(result
            .results
            .into_iter()
            .map(|user| {
                let name = user.display_name.unwrap_or_else(|| user.user_id.clone());
                (user.user_id, name)
            })
            .collect())
    }

    pub async fn room(&self, id: &str) -> Result<Room> {
        let events: Vec<StateEvent> = self
            .get(&["rooms", id, "state"])
            .await
            .context("read Matrix room state")?;
        let mut room = Room {
            encrypted: false,
            canonical_alias: None,
            profile: Profile {
                name: id.to_owned(),
                avatar: None,
            },
            members: BTreeSet::new(),
            names: BTreeMap::new(),
        };
        let mut name = None;
        let mut joined = false;
        for event in events {
            match event.kind.as_str() {
                "m.room.encryption" if event.state_key.is_empty() => room.encrypted = true,
                "m.room.name" => name = text_field(&event.content, "name").map(str::to_owned),
                "m.room.canonical_alias" => {
                    room.canonical_alias = text_field(&event.content, "alias").map(str::to_owned)
                }
                "m.room.avatar" => {
                    room.profile.avatar = text_field(&event.content, "url").map(str::to_owned)
                }
                "m.room.member" => {
                    let membership = text_field(&event.content, "membership");
                    if event.state_key == self.user && membership == Some("join") {
                        joined = true;
                    }
                    if matches!(membership, Some("join" | "invite")) {
                        if let Some(name) = text_field(&event.content, "displayname") {
                            room.names.insert(event.state_key.clone(), name.to_owned());
                        }
                        room.members.insert(event.state_key);
                    }
                }
                _ => {}
            }
        }
        if !joined {
            return Err(MatrixError {
                status: StatusCode::FORBIDDEN,
                code: Some("M_NOT_JOINED".into()),
            }
            .into());
        }
        if let Some(name) = name.or_else(|| room.canonical_alias.clone()) {
            room.profile.name = name;
        }
        Ok(room)
    }

    pub async fn profile(&self, user: &str) -> Result<Profile> {
        let info = match self.get::<UserProfile>(&["profile", user]).await {
            Ok(info) => info,
            Err(err) if forbidden(&err) || missing(&err) => UserProfile {
                displayname: None,
                avatar_url: None,
            },
            Err(err) => return Err(err).context("read Matrix user profile"),
        };
        Ok(Profile {
            name: info
                .displayname
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| user.to_owned()),
            avatar: info.avatar_url,
        })
    }

    pub async fn direct_rooms(&self) -> Result<BTreeMap<String, Vec<String>>> {
        match self
            .get(&["user", &self.user, "account_data", "m.direct"])
            .await
        {
            Err(err) if missing(&err) => Ok(BTreeMap::new()),
            result => result.context("read Matrix direct-chat list"),
        }
    }

    pub async fn join(&self, room: &str) -> Result<String> {
        Ok(self
            .post::<RoomId>(&["join", room], &json!({}))
            .await?
            .room_id)
    }

    pub async fn leave(&self, room: &str) -> Result<()> {
        let _: Value = self.post(&["rooms", room, "leave"], &json!({})).await?;
        Ok(())
    }

    fn sync_request(&self, since: Option<&str>, rooms: &[&str]) -> RequestBuilder {
        let (rooms, wait, deadline) = if since.is_some() {
            (rooms, "30000", Duration::from_secs(60))
        } else {
            // The first response only establishes a cursor.
            (&[][..], "0", Duration::from_secs(120))
        };
        let filter = json!({
            "presence": {"types": []},
            "account_data": {"types": []},
            "room": {
                "rooms": rooms,
                "include_leave": !rooms.is_empty(),
                "timeline": {"types": ROOM_EVENT_TYPES, "limit": 100},
                "state": {"types": []},
                "ephemeral": {"types": []},
                "account_data": {"types": []}
            }
        })
        .to_string();
        let mut request = self
            .request(Method::GET, CLIENT, &["sync"])
            .timeout(deadline)
            .query(&[
                ("timeout", wait),
                ("set_presence", "offline"),
                ("filter", &filter),
            ]);
        if let Some(since) = since {
            request = request.query(&[("since", since)]);
        }
        request
    }

    pub async fn sync(&self, since: Option<&str>, rooms: &[&str]) -> Result<Sync> {
        let mut sync: Sync = Self::decode(self.sync_request(since, rooms))
            .await
            .context(if since.is_some() {
                "incremental /sync"
            } else {
                "initial /sync"
            })?;
        if let Some(since) = since {
            for room in rooms {
                let Some(join) = sync.rooms.join.get_mut(*room) else {
                    continue;
                };
                let timeline = &mut join.timeline;
                if timeline.limited {
                    let start = timeline
                        .prev_batch
                        .take()
                        .context("Matrix timeline omitted its pagination token")?;
                    let mut gap = self
                        .gap(room, start, since)
                        .await
                        .context("fill Matrix timeline gap")?;
                    gap.append(&mut timeline.events);
                    timeline.events = gap;
                }
            }
        }
        Ok(sync)
    }

    async fn gap(&self, room: &str, mut from: String, to: &str) -> Result<Vec<Event>> {
        #[derive(Deserialize)]
        struct Page {
            chunk: Vec<Event>,
            end: Option<String>,
        }
        let mut events = Vec::new();
        let filter = json!({"types": ROOM_EVENT_TYPES}).to_string();
        while from != to {
            let page: Page = Self::decode(
                self.request(Method::GET, CLIENT, &["rooms", room, "messages"])
                    .query(&[
                        ("from", from.as_str()),
                        ("to", to),
                        ("dir", "b"),
                        ("limit", "100"),
                        ("filter", filter.as_str()),
                    ]),
            )
            .await?;
            events.extend(page.chunk);
            match page.end {
                Some(end) if end != from => from = end,
                Some(_) => bail!("Matrix returned a non-advancing pagination token"),
                None => break,
            }
        }
        events.reverse();
        Ok(events)
    }

    pub async fn send(&self, room: &str, txn: &str, msg: &Value) -> Result<String> {
        self.send_event(room, "m.room.message", txn, msg).await
    }

    pub async fn send_read_receipt(&self, room: &str, event: &str) -> Result<()> {
        let _: Value = self
            .post(&["rooms", room, "receipt", "m.read", event], &json!({}))
            .await?;
        Ok(())
    }

    pub async fn react(
        &self,
        room: &str,
        txn: &str,
        target: &str,
        key: &str,
    ) -> Result<Option<String>> {
        let body =
            json!({"m.relates_to": {"event_id": target, "key": key, "rel_type": "m.annotation"}});
        match self.send_event(room, "m.reaction", txn, &body).await {
            Err(error)
                if error
                    .downcast_ref::<MatrixError>()
                    .is_some_and(|err| err.code.as_deref() == Some("M_DUPLICATE_ANNOTATION")) =>
            {
                Ok(None)
            }
            result => result.map(Some),
        }
    }

    pub async fn redact(&self, room: &str, txn: &str, target: &str) -> Result<()> {
        match self
            .put::<Value>(&["rooms", room, "redact", target, txn], &json!({}))
            .await
        {
            Err(error) if missing(&error) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    async fn send_event(
        &self,
        room: &str,
        event_type: &str,
        txn: &str,
        body: &Value,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct Sent {
            event_id: String,
        }
        Ok(self
            .put::<Sent>(&["rooms", room, "send", event_type, txn], body)
            .await?
            .event_id)
    }

    pub async fn download(&self, uri: &str) -> Result<Option<Media>> {
        let Some((server, id)) = uri
            .strip_prefix("mxc://")
            .and_then(|uri| uri.split_once('/'))
        else {
            return Ok(None);
        };
        if server.is_empty() || id.is_empty() || id.contains('/') {
            return Ok(None);
        }
        let result = Self::checked(self.request(
            Method::GET,
            &["_matrix", "client", "v1"],
            &["media", "download", server, id],
        ))
        .await;
        let mut response = match result {
            Err(err) if missing(&err) => {
                match Self::checked(self.request(
                    Method::GET,
                    &["_matrix", "media", "v3"],
                    &["download", server, id],
                ))
                .await
                {
                    Err(err) if unavailable_media(&err) => return Ok(None),
                    result => result?,
                }
            }
            Err(err) if unavailable_media(&err) => return Ok(None),
            result => result?,
        };
        if response
            .content_length()
            .is_some_and(|size| size > MEDIA_LIMIT as u64)
        {
            return Ok(None);
        }
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > MEDIA_LIMIT {
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(Media { bytes, mime }))
    }

    pub async fn upload(&self, file: Media, name: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Upload {
            content_uri: String,
        }
        let result = Self::decode::<Upload>(
            self.request(Method::POST, &["_matrix", "media", "v3"], &["upload"])
                .query(&[("filename", name)])
                .header(reqwest::header::CONTENT_TYPE, file.mime)
                .body(file.bytes),
        )
        .await;
        let response = match result {
            Err(err) if unavailable_media(&err) => return Ok(None),
            result => result?,
        };
        ensure!(
            response.content_uri.starts_with("mxc://"),
            "invalid Matrix media URI"
        );
        Ok(Some(response.content_uri))
    }

    pub fn local_alias(&self, localpart: &str) -> Result<String> {
        let (_, server) = self
            .user
            .split_once(':')
            .context("invalid Matrix user ID")?;
        Ok(format!("#{localpart}:{server}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_receipts_use_public_reads_from_the_intended_peer() -> Result<()> {
        let user = "@owner:example.org";
        let peer = "@peer:example.org";
        let ephemeral: Ephemeral = serde_json::from_value(json!({"events": [{
            "type": "m.receipt", "content": {
                "$main": {"m.read": {peer: {"thread_id": "main"}}},
                "$public": {"m.read": {peer: {"ts": 2}}},
                "$own": {"m.read": {user: {"ts": 3}}},
                "$private": {"m.read.private": {peer: {"ts": 4}}},
                "$thread": {"m.read": {peer: {"thread_id": "$root"}}},
                "$other": {"m.read": {"@other:example.org": {"ts": 5}}}
            }
        }]}))?;
        assert_eq!(
            ephemeral.read_targets(user, Some(peer)).collect::<Vec<_>>(),
            ["$main", "$public"]
        );
        assert_eq!(
            ephemeral.read_targets(user, None).collect::<Vec<_>>(),
            ["$main", "$other", "$public"]
        );
        Ok(())
    }

    #[test]
    fn a_matrix_reply_selects_the_parent_and_strips_only_legacy_fallback() -> Result<()> {
        let mut reply: Event = serde_json::from_value(json!({
            "type": "m.room.message", "event_id": "$reply", "sender": "@me:example.org",
            "content": {
                "m.relates_to": {"m.in_reply_to": {"event_id": "$parent"}},
                "msgtype": "m.text"
            }
        }))?;
        assert_eq!(reply.reply_target(), Some("$parent"));
        assert_eq!(
            strip_reply_fallback("> <@alice:example.org> hello\r\n> second line\r\n\r\nthanks"),
            "thanks"
        );
        assert_eq!(
            strip_reply_fallback("> * <@alice:example.org> waves\n\nhi"),
            "hi"
        );
        assert_eq!(
            strip_reply_fallback("> a deliberate quote\n\nmy message"),
            "> a deliberate quote\n\nmy message"
        );
        reply.content["m.relates_to"]["rel_type"] = json!("m.thread");
        reply.content["m.relates_to"]["is_falling_back"] = json!(true);
        assert_eq!(reply.reply_target(), None);
        Ok(())
    }

    #[test]
    fn reactions_and_both_redaction_formats_preserve_the_event_target() -> Result<()> {
        let reaction: Event = serde_json::from_value(json!({
            "type": "m.reaction", "event_id": "$reaction", "sender": "@me:example.org",
            "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": "$message", "key": "❤️"}}
        }))?;
        assert_eq!(reaction.annotation(), Some(("$message", "❤️")));
        for redaction in [
            json!({"type": "m.room.redaction", "event_id": "$redaction", "sender": "@me:example.org", "redacts": "$reaction"}),
            json!({"type": "m.room.redaction", "event_id": "$redaction", "sender": "@me:example.org", "content": {"redacts": "$reaction"}}),
        ] {
            let event: Event = serde_json::from_value(redaction)?;
            assert_eq!(event.redacted_event(), Some("$reaction"));
        }
        let legacy: Event =
            serde_json::from_value(json!({"event_id": "$old", "sender": "@me:example.org"}))?;
        assert_eq!(legacy.kind, "m.room.message");
        Ok(())
    }

    #[test]
    fn encrypted_dm_is_recognized_but_unavailable_for_plaintext_forwarding() {
        let user = "@malta:example.org";
        let peer = "@peer:elsewhere.example";
        let room = Room {
            encrypted: true,
            canonical_alias: None,
            profile: Profile {
                name: String::new(),
                avatar: None,
            },
            members: BTreeSet::from([user.to_owned(), peer.to_owned()]),
            names: BTreeMap::new(),
        };
        assert!(room.is_direct_between(user, peer));
        assert!(!room.allows(user, Some(peer)));
        assert!(!room.is_direct_between(user, "@other:example.org"));
    }

    #[test]
    fn a_previously_generated_room_is_excluded_from_direct_chat_selection() {
        let legacy_alias = "#malta-old:example.org";
        let room = Room {
            encrypted: false,
            canonical_alias: Some(legacy_alias.to_owned()),
            profile: Profile {
                name: "Chat with a custom room name".into(),
                avatar: None,
            },
            members: BTreeSet::new(),
            names: BTreeMap::new(),
        };
        assert!(room.has_alias(legacy_alias));
        assert!(!room.has_alias("#malta-other:example.org"));
    }

    #[test]
    fn gateway_status_survives_operation_context() {
        let error = anyhow::Error::new(MatrixError {
            status: StatusCode::BAD_GATEWAY,
            code: None,
        })
        .context("create private Matrix room");
        assert!(gateway_failed(&error));
        assert!(!missing(&error));
    }

    #[test]
    fn sync_bootstraps_without_room_history_then_polls_selected_rooms() -> Result<()> {
        let matrix = Matrix {
            client: Client::new(),
            base: Url::parse("https://matrix.example.org")?,
            token: "test-token".into(),
            user: "@malta:example.org".into(),
        };
        let room = "!bridge:example.org";
        let initial = matrix.sync_request(None, &[room]).build()?;
        let initial_query: BTreeMap<_, _> = initial.url().query_pairs().into_owned().collect();
        let initial_filter: Value = serde_json::from_str(&initial_query["filter"])?;
        assert_eq!(initial_filter["room"]["rooms"], json!([]));
        assert_eq!(initial_filter["room"]["include_leave"], false);
        assert_eq!(initial_query["timeout"], "0");
        assert!(!initial_query.contains_key("since"));
        assert_eq!(initial.timeout(), Some(&Duration::from_secs(120)));

        let next = matrix.sync_request(Some("cursor"), &[room]).build()?;
        let next_query: BTreeMap<_, _> = next.url().query_pairs().into_owned().collect();
        let next_filter: Value = serde_json::from_str(&next_query["filter"])?;
        assert_eq!(next_filter["room"]["rooms"], json!([room]));
        assert_eq!(next_filter["room"]["include_leave"], true);
        assert_eq!(next_query["since"], "cursor");
        assert_eq!(next_query["timeout"], "30000");
        assert_eq!(next.timeout(), Some(&Duration::from_secs(60)));
        Ok(())
    }
}
