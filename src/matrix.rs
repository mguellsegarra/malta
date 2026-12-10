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
const MESSAGE_FILTER: &str = r#"{"types":["m.room.message"]}"#;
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

pub fn creation_may_have_succeeded(error: &anyhow::Error) -> bool {
    gateway_failed(error)
        || error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
        || error
            .downcast_ref::<MatrixError>()
            .is_some_and(|err| err.code.as_deref() == Some("M_ROOM_IN_USE"))
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Event {
    pub event_id: String,
    pub sender: String,
    #[serde(default)]
    pub content: Value,
    #[serde(default)]
    pub unsigned: Value,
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
    invite_only: bool,
    members: BTreeSet<String>,
    names: BTreeMap<String, String>,
}

impl Room {
    pub fn sender_name<'a>(&'a self, user: &'a str) -> &'a str {
        self.names.get(user).map_or(user, String::as_str)
    }

    pub fn allows(&self, user: &str, direct: Option<&str>) -> bool {
        !self.encrypted
            && direct.is_none_or(|peer| {
                self.members.contains(peer) && self.has_only_dm_members(user, peer)
            })
    }

    pub fn can_resume_direct_invite(&self, user: &str, peer: &str) -> bool {
        !self.encrypted && self.invite_only && self.has_only_dm_members(user, peer)
    }

    fn has_only_dm_members(&self, user: &str, peer: &str) -> bool {
        self.members
            .iter()
            .all(|member| member == user || member == peer)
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
                "ephemeral": {"types": []},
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
            invite_only: false,
            profile: Profile {
                name: id.to_owned(),
                avatar: None,
            },
            members: BTreeSet::new(),
            names: BTreeMap::new(),
        };
        let mut name = None;
        let mut alias = None;
        let mut joined = false;
        for event in events {
            match event.kind.as_str() {
                "m.room.encryption" if event.state_key.is_empty() => room.encrypted = true,
                "m.room.join_rules" if event.state_key.is_empty() => {
                    room.invite_only = text_field(&event.content, "join_rule") == Some("invite");
                }
                "m.room.name" => name = text_field(&event.content, "name").map(str::to_owned),
                "m.room.canonical_alias" => {
                    alias = text_field(&event.content, "alias").map(str::to_owned)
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
        if let Some(name) = name.or(alias) {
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

    pub async fn record_direct(&self, room: &str, user: &str) -> Result<()> {
        let mut mapping = self.direct_rooms().await?;
        let rooms = mapping.entry(user.to_owned()).or_default();
        if !rooms.iter().any(|id| id == room) {
            rooms.push(room.to_owned());
            let _: Value = self
                .put(
                    &["user", &self.user, "account_data", "m.direct"],
                    &json!(mapping),
                )
                .await
                .context("save Matrix direct-chat mapping")?;
        }
        Ok(())
    }

    pub async fn create_direct(&self, alias_localpart: &str) -> Result<String> {
        let response: RoomId = self
            .post(
                &["createRoom"],
                &json!({
                    "visibility": "private",
                    "preset": "private_chat",
                    "room_alias_name": alias_localpart,
                }),
            )
            .await
            .context("create private Matrix room")?;
        Ok(response.room_id)
    }

    pub async fn invite_direct(&self, room: &str, user: &str) -> Result<()> {
        // Write the membership state so the invitee can identify the room as a DM.
        let _: Value = self
            .put(
                &["rooms", room, "state", "m.room.member", user],
                &json!({"membership": "invite", "is_direct": true}),
            )
            .await
            .context("invite Matrix user to the saved room")?;
        Ok(())
    }

    pub async fn resolve(&self, alias: &str) -> Result<String> {
        Ok(self
            .get::<RoomId>(&["directory", "room", alias])
            .await
            .context("look up the saved Matrix room alias")?
            .room_id)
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
                "timeline": {"types": ["m.room.message"], "limit": 100},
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
        while from != to {
            let page: Page = Self::decode(
                self.request(Method::GET, CLIENT, &["rooms", room, "messages"])
                    .query(&[
                        ("from", from.as_str()),
                        ("to", to),
                        ("dir", "b"),
                        ("limit", "100"),
                        ("filter", MESSAGE_FILTER),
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
        #[derive(Deserialize)]
        struct Sent {
            event_id: String,
        }
        Ok(self
            .put::<Sent>(&["rooms", room, "send", "m.room.message", txn], msg)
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
    fn a_private_dm_can_resume_after_room_creation_without_an_invite() {
        let user = "@malta:example.org";
        let peer = "@peer:elsewhere.example";
        let mut room = Room {
            encrypted: false,
            invite_only: true,
            profile: Profile {
                name: String::new(),
                avatar: None,
            },
            members: BTreeSet::from([user.to_owned()]),
            names: BTreeMap::new(),
        };
        assert!(room.can_resume_direct_invite(user, peer));
        assert!(!room.allows(user, Some(peer)));
        room.members.insert(peer.to_owned());
        assert!(room.allows(user, Some(peer)));
        room.members.insert("@other:example.org".to_owned());
        assert!(!room.can_resume_direct_invite(user, peer));
        room.members.remove("@other:example.org");
        room.invite_only = false;
        assert!(!room.can_resume_direct_invite(user, peer));
        room.invite_only = true;
        room.encrypted = true;
        assert!(!room.can_resume_direct_invite(user, peer));
    }

    #[test]
    fn gateway_status_survives_operation_context() {
        let error = anyhow::Error::new(MatrixError {
            status: StatusCode::BAD_GATEWAY,
            code: None,
        })
        .context("create private Matrix room");
        assert!(gateway_failed(&error));
        assert!(creation_may_have_succeeded(&error));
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
