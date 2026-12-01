//! Rec EOS's public community API (`/web/community/*` on [`crate::receos::API_ROOT`]),
//! the same reads rec-eos.com shows, reshaped into the envelopes the page
//! already reads for the other networks (`{Results, TotalResults, TotalKnown}`,
//! PascalCase rooms and photos, camelCase people).
//!
//! Nothing here signs in. Players are named by username: the API filters a
//! player's rooms and photos by username, and its player search has no ids, so
//! a Rec EOS player's `id` in the page is their username.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::receos::{API_ROOT, USER_AGENT};

/// Rows the API sends per page: rooms 24, photos 20 (each asks for one more to
/// tell whether another page exists, and says so as `hasMore`).
const ROOMS_PAGE: i64 = 24;
const PHOTOS_PAGE: i64 = 20;
const PLAYERS_PAGE: i64 = 30;

/// Pages fetched at most to serve one request.
const MAX_PAGES: i64 = 6;

/// Largest answer read. A page is a few dozen rows.
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// HTTPS only, except in a debug build pointed at a local test server
/// (`RECEOS_API_ROOT`, see `receos_social::api_root`).
fn http() -> reqwest::Client {
    let b = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20));
    #[cfg(not(debug_assertions))]
    let b = b.https_only(true);
    b.build().unwrap_or_default()
}

async fn get_json(path_and_query: &str) -> Result<Value, String> {
    let res = http()
        .get(format!("{}{path_and_query}", crate::receos_social::api_root()))
        .send()
        .await
        .map_err(|e| format!("Couldn't reach Rec EOS: {e}"))?;
    let status = res.status();
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err("Rec EOS sent more than expected.".into());
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| format!("Rec EOS answered {status}."))?;
    if !status.is_success() {
        let msg = body["error"].as_str().map(str::to_string).unwrap_or_else(|| format!("Rec EOS answered {status}."));
        return Err(msg);
    }
    Ok(body)
}

fn enc(s: &str) -> String {
    crate::vanilla::urlencoding(s)
}

/// An image the API names (`image_name`, `profile_image`), as an address. The
/// game's stand-in names have no file.
pub(crate) fn image_url(name: &str) -> String {
    let ok = name != "DefaultProfileImage"
        && (16..=68).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
    if ok {
        format!("{API_ROOT}/files/{}", enc(name))
    } else {
        String::new()
    }
}

/// A username the API's player routes take.
fn valid_username(name: &str) -> bool {
    (3..=20).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// The rows for `skip..skip+take` of a list the API pages `page` at a time
/// from `?skip=`, and whether more follow.
async fn paged(path: &str, params: &str, skip: i64, take: i64, page: i64) -> Result<(Vec<Value>, bool), String> {
    let skip = skip.max(0);
    let take = take.max(1);
    let mut rows: Vec<Value> = Vec::new();
    let mut at = skip;
    let mut more = true;
    for _ in 0..MAX_PAGES {
        let sep = if params.is_empty() { "" } else { "&" };
        let body = get_json(&format!("{path}?{params}{sep}skip={at}")).await?;
        let items = body["items"].as_array().cloned().unwrap_or_default();
        more = body["hasMore"].as_bool().unwrap_or(false);
        at += items.len() as i64;
        rows.extend(items);
        if !more || rows.len() as i64 > take || at - skip >= page * MAX_PAGES {
            break;
        }
    }
    let extra = rows.len() as i64 > take;
    rows.truncate(take as usize);
    Ok((rows, more || extra))
}

fn envelope(rows: Vec<Value>, skip: i64, more: bool) -> Value {
    let shown = skip.max(0) + rows.len() as i64;
    json!({
        "success": true,
        "data": {
            "Results": rows,
            "TotalResults": if more { shown + 1 } else { shown },
            "TotalKnown": !more,
        }
    })
}

fn tags_of(room: &Value) -> Vec<String> {
    let raw = s(room, "tags");
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

fn room_row(r: &Value) -> Value {
    let creator = s(r, "username");
    json!({
        "RoomId": r.get("room_id").cloned().unwrap_or(Value::Null),
        "Name": s(r, "name"),
        "Description": s(r, "description"),
        "ImageName": s(r, "image_name"),
        "ThumbUrl": image_url(s(r, "image_name")),
        "CreatorUsername": if creator.is_empty() { "Unknown" } else { creator },
        "CreatorDisplayName": s(r, "display_name"),
        "CreatorPlayerId": creator,
        "CreatorAvatarUrl": image_url(s(r, "profile_image")),
        "CheerCount": n(r, "cheers"),
        "FavoriteCount": r["favorites"].as_i64(),
        "VisitCount": n(r, "visits"),
        // Players in the room now (the server counts them from its join
        // tickets); null from a server that doesn't say, which shows no badge.
        "ActivePlayerCount": n(r, "players"),
        "LivePlayers": r.get("players").and_then(Value::as_i64).map_or(Value::Null, Value::from),
        "MaxPlayers": r.get("capacity").cloned().unwrap_or(Value::Null),
        "CreatedAt": s(r, "created_at"),
        "Tags": tags_of(r),
        "Accessibility": "",
    })
}

fn person_row(p: &Value) -> Value {
    let username = s(p, "username");
    let display = s(p, "display_name");
    json!({
        "id": username,
        "userName": username,
        "displayName": if display.is_empty() { username } else { display },
        "bio": "",
        "profileImage": s(p, "profile_image"),
        "AvatarUrl": image_url(s(p, "profile_image")),
        // Only the online list says (its "online"); a search doesn't.
        "isOnline": p.get("online").and_then(Value::as_bool).map_or(Value::Null, Value::from),
        "level": p.get("level").cloned().unwrap_or(Value::Null),
        "isDeveloper": false,
        "isModerator": false,
        "isCommunityTeam": false,
    })
}

fn photo_row(p: &Value) -> Value {
    let username = s(p, "username");
    json!({
        "Id": p.get("id").cloned().unwrap_or(Value::Null),
        "ImageName": s(p, "image_name"),
        "ThumbUrl": image_url(s(p, "image_name")),
        "RoomId": p.get("room_id").cloned().unwrap_or(Value::Null),
        "RoomName": s(p, "room_name"),
        "CreatorPlayerId": username,
        "CreatorUsername": username,
        "CreatorDisplayName": if s(p, "display_name").is_empty() { username } else { s(p, "display_name") },
        "CreatorAvatarUrl": image_url(s(p, "profile_image")),
        "Description": "",
        "CheerCount": n(p, "cheers"),
        "CommentCount": Value::Null,
        "CreatedAt": s(p, "created_at"),
        "TaggedPlayers": [],
    })
}

// ─── Rooms ──────────────────────────────────────────────────────────────────

/// Rooms, newest first for sort 1, busiest first for sort 5 (Most players),
/// otherwise most cheered. A tag is searched
/// for like text (the API's search covers names, descriptions and tags) and
/// then checked against each room's tags.
pub async fn fetch_rooms(skip: i64, take: i64, query: &str, tag: &str, sort_by: i64, images: Option<&Path>) -> Value {
    let query = query.trim();
    let tag = tag.trim().to_lowercase();
    let q = if query.is_empty() { tag.as_str() } else { query };
    let mut params = format!("q={}", enc(q));
    match sort_by {
        1 => params.push_str("&sort=new"),
        5 => params.push_str("&sort=players"),
        _ => {}
    }
    if tag.is_empty() || query.is_empty() {
        return match paged("/web/community/rooms", &params, skip, take, ROOMS_PAGE).await {
            Ok((rows, more)) => {
                let mut rows: Vec<Value> = rows
                    .iter()
                    .filter(|r| tag.is_empty() || tags_of(r).iter().any(|t| t.eq_ignore_ascii_case(&tag)))
                    .map(room_row)
                    .collect();
                // Rec Room's own rooms with people in them go on the first
                // page (not under a tag or Newest: they have neither).
                if skip <= 0 && tag.is_empty() && sort_by != 1 {
                    let mut busy = busy_built_in(query, images).await;
                    busy.append(&mut rows);
                    rows = busy;
                    if sort_by == 5 {
                        // Most players: one order over both (stable, so ties keep the server's).
                        rows.sort_by_key(|r| std::cmp::Reverse(r["LivePlayers"].as_i64().unwrap_or(0)));
                    }
                }
                envelope(rows, skip, more)
            }
            Err(e) => json!({ "success": false, "error": e }),
        };
    }
    // Both a search and a tag: the search goes to the API, and the tag is
    // applied to what comes back.
    match paged("/web/community/rooms", &params, 0, ROOMS_PAGE * MAX_PAGES, ROOMS_PAGE).await {
        Ok((rows, more)) => {
            let matched: Vec<Value> = rows
                .iter()
                .filter(|r| tags_of(r).iter().any(|t| t.eq_ignore_ascii_case(&tag)))
                .map(room_row)
                .collect();
            let page: Vec<Value> = matched.iter().skip(skip.max(0) as usize).take(take.max(1) as usize).cloned().collect();
            let after = (skip.max(0) + page.len() as i64) < matched.len() as i64;
            envelope(page, skip, after || more)
        }
        Err(e) => json!({ "success": false, "error": e }),
    }
}

/// Rec Room's own rooms (the server's `BUILT_IN_ROOMS`, less dorms and the
/// first-run rooms) as the game names them, which is also their picture's
/// file name in the game's `UserData/RecEOS-images`.
const BUILT_IN_ROOMS: &[&str] = &[
    "RecCenter", "3DCharades", "Legacy3DCharades", "TheInkSpace", "DiscGolfLake", "DiscGolfPropulsion",
    "Dodgeball", "Paddleball", "Paintball", "PaintballVR", "GoldenTrophy", "TheRiseofJumbotron", "CrimsonCauldron",
    "IsleOfLostSkulls", "Soccer", "LaserTag", "LaserTagCyberJunk", "RecRoyaleSquads", "RecRoyaleSolos", "Lounge",
    "PerformanceHall", "MakerRoom", "Park", "River", "Homestead", "Quarry", "Clearcut", "Spillway", "Lake",
    "PropulsionTestRange", "Gym", "Stadium", "Hangar", "CyberJunkCity", "DodgeballVR", "Crescendo", "Bowling",
    "BowlingAlley", "AnimationRecordingStudio", "StuntRunner", "StuntRunnerBaseRoom", "ARRoom", "PaintballRiver",
    "PaintballHomestead", "PaintballQuarry", "PaintballClearcut", "PaintballSpillway", "PaintballDriveIn", "DriveIn",
    "RecRally", "GoldenTrophyExtreme", "TheRiseofJumbotronExtreme", "CrimsonCauldronExtreme",
    "IsleOfLostSkullsExtreme", "CrescendoExtreme",
];

/// Largest room picture read from the game folder (they are about 125 KB).
const MAX_ROOM_IMAGE: u64 = 512 * 1024;

/// A built-in room's picture from the installed game, as a data URL; the
/// Rec EOS pattern when the game isn't installed or has no picture for it.
fn built_in_image(images: Option<&Path>, name: &str) -> String {
    use base64::Engine as _;
    for (ext, mime) in [("jpg", "image/jpeg"), ("png", "image/png")] {
        let Some(path) = images.map(|d| d.join(format!("{name}.{ext}"))) else { break };
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() || meta.len() > MAX_ROOM_IMAGE {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            return format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes));
        }
    }
    "./assets/receos-pattern.jpg".into()
}

/// One of Rec Room's own rooms as a room row. No id (the game numbers them
/// itself), so PLAY goes by name, as for any room.
fn built_in_row(name: &str, players: i64, images: Option<&Path>) -> Value {
    json!({
        "RoomId": Value::Null,
        "Name": name,
        "Description": "One of Rec Room's own rooms.",
        "ImageName": "",
        "ThumbUrl": built_in_image(images, name),
        "CreatorUsername": "Coach",
        "CreatorDisplayName": "Coach",
        "CreatorPlayerId": Value::Null,
        "CreatorAvatarUrl": "",
        "LivePlayers": players,
        "BuiltIn": true,
        "Tags": [],
        "Accessibility": "",
    })
}

/// Rec Room's own rooms with players in a public copy now
/// (`/web/community/builtin`, which counts no private copies and no dorms),
/// busiest first, matching a search by name. None when the server doesn't say.
async fn busy_built_in(query: &str, images: Option<&Path>) -> Vec<Value> {
    let Ok(body) = get_json("/web/community/builtin").await else { return Vec::new() };
    let query = query.trim().trim_start_matches('^').to_lowercase();
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|it| {
                    let players = it["players"].as_i64().filter(|n| *n > 0)?;
                    let key = it["name"].as_str()?;
                    let name = BUILT_IN_ROOMS.iter().find(|n| n.eq_ignore_ascii_case(key))?;
                    (query.is_empty() || name.to_lowercase().contains(&query)).then(|| built_in_row(name, players, images))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The tag rail: the tags on the most popular rooms.
pub async fn fetch_filters() -> Value {
    let mut tally: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    if let Ok((rows, _)) = paged("/web/community/rooms", "q=", 0, ROOMS_PAGE * 4, ROOMS_PAGE).await {
        for r in &rows {
            for t in tags_of(r) {
                *tally.entry(t.to_lowercase()).or_insert(0) += 1;
            }
        }
    }
    let mut ranked: Vec<(String, usize)> = tally.into_iter().filter(|(_, c)| *c > 1).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let tags: Vec<String> = ranked.into_iter().map(|(t, _)| t).take(16).collect();
    json!({ "success": true, "data": { "PinnedFilters": [], "PopularFilters": tags } })
}

async fn room_by_name(name: &str) -> Result<Option<Value>, String> {
    let name = name.trim().trim_start_matches('^');
    let (rows, _) = paged("/web/community/rooms", &format!("q={}", enc(name)), 0, ROOMS_PAGE * 2, ROOMS_PAGE).await?;
    Ok(rows.into_iter().find(|r| s(r, "name").eq_ignore_ascii_case(name)))
}

pub async fn room_web_details(name: &str) -> Value {
    match room_by_name(name).await {
        Ok(Some(r)) => json!({
            "success": true,
            "cheers": n(&r, "cheers").to_string(),
            "favorites": r["favorites"].as_i64().map(|count| count.to_string()).unwrap_or_default(),
            "visits": n(&r, "visits").to_string(),
            "description": s(&r, "description"),
            "creatorAvatar": image_url(s(&r, "profile_image")),
        }),
        Ok(None) => json!({ "success": false, "error": "Room not found." }),
        Err(e) => json!({ "success": false, "error": e }),
    }
}

/// Players in one room now, for the room's page (a list row may be minutes
/// old). `players` is null when the server doesn't count them.
pub async fn room_players(room_id: i64) -> Value {
    match get_json(&format!("/web/community/rooms/{room_id}")).await {
        Ok(r) => json!({ "players": r.get("players").and_then(Value::as_i64) }),
        Err(_) => json!({ "players": null }),
    }
}

/// This week's challenges for someone not signed in (`completed` null).
pub async fn weekly() -> Result<Value, String> {
    get_json("/web/community/weekly").await
}

pub async fn fetch_user_rooms(username: &str, skip: i64, take: i64) -> Value {
    let username = username.trim();
    if !valid_username(username) {
        return json!({ "success": false, "error": "Invalid player." });
    }
    match paged("/web/community/rooms", &format!("q=&player={}", enc(&username.to_lowercase())), skip, take, ROOMS_PAGE).await {
        Ok((rows, more)) => envelope(rows.iter().map(room_row).collect(), skip, more),
        Err(e) => json!({ "success": false, "error": e }),
    }
}

// ─── People ─────────────────────────────────────────────────────────────────

/// Player search. Without a search (or with one letter, which the API's
/// search doesn't take), players online now, then the most recently seen.
pub async fn fetch_people(skip: i64, take: i64, query: &str) -> Value {
    let query = query.trim();
    if query.chars().count() < 2 {
        return match paged("/web/community/online", "", skip, take, PLAYERS_PAGE).await {
            Ok((rows, more)) => envelope(rows.iter().map(person_row).collect(), skip, more),
            Err(e) => json!({ "success": false, "error": e }),
        };
    }
    match get_json(&format!("/web/community/players?q={}", enc(query))).await {
        Ok(body) => {
            let all: Vec<Value> = body["items"].as_array().cloned().unwrap_or_default();
            let total = all.len() as i64;
            let rows: Vec<Value> = all.iter().skip(skip.max(0) as usize).take(take.max(1) as usize).map(person_row).collect();
            json!({ "success": true, "data": { "Results": rows, "TotalResults": total, "TotalKnown": true } })
        }
        Err(e) => json!({ "success": false, "error": e }),
    }
}

/// A profile, in the shape `fetch_user_web_details` returns for every network.
pub async fn user_web_details(username: &str) -> Value {
    let username = username.trim();
    if !valid_username(username) {
        return json!({ "success": false, "error": "No such player." });
    }
    // The banner is the player's newest public photo, as rec-eos.com shows it.
    let profile_path = format!("/web/community/players/{}", enc(username));
    let photos_path = format!("/web/community/photos?player={}", enc(&username.to_lowercase()));
    let (profile, photos) = tokio::join!(get_json(&profile_path), get_json(&photos_path));
    let banner = photos
        .ok()
        .and_then(|p| p["items"].as_array().and_then(|a| a.first()).map(|x| image_url(s(x, "image_name"))))
        .unwrap_or_default();
    match profile {
        Ok(body) => {
            let a = &body["account"];
            let st = &body["stats"];
            let roles: Vec<String> = body["roles"]
                .as_array()
                .map(|r| r.iter().filter_map(|x| x.as_str().map(str::to_lowercase)).collect())
                .unwrap_or_default();
            json!({
                "success": true,
                "id": s(a, "username"),
                "accountId": a.get("accountId").cloned().unwrap_or(Value::Null),
                "userName": s(a, "username"),
                "displayName": s(a, "displayName"),
                "cheers": body.get("cheers").filter(|cheers| cheers.is_object()),
                "friends": n(st, "friends").to_string(),
                "subscribers": n(st, "subscribers").to_string(),
                "visits": "",
                "bio": s(a, "bio"),
                "banner": banner,
                "avatar": image_url(s(a, "profileImage")),
                "level": a.get("level").cloned().unwrap_or(Value::Null),
                "isOnline": st.get("online").and_then(Value::as_bool),
                // What the profile's status line reads. Online = public
                // presence in the last 22 minutes (the API's own rule).
                "status": match st.get("online").and_then(Value::as_bool) {
                    Some(true) => "ONLINE",
                    Some(false) => "OFFLINE",
                    None => "",
                },
                "isDeveloper": roles.iter().any(|r| r == "developer"),
                "isModerator": roles.iter().any(|r| r == "moderator"),
            })
        }
        Err(e) => json!({ "success": false, "error": e }),
    }
}

pub async fn fetch_user_inventions(username: &str, skip: i64, take: i64) -> Value {
    let username = username.trim();
    if !valid_username(username) {
        return json!({ "success": false, "error": "Invalid player." });
    }
    let params = format!("player={}", enc(&username.to_lowercase()));
    match paged("/web/community/inventions", &params, skip, take, 24).await {
        Ok((rows, more)) => {
            let rows = rows.iter().map(|i| {
                crate::stella_api::profile_invention_row(i, image_url(s(i, "ImageName")))
            }).collect();
            envelope(rows, skip, more)
        }
        Err(e) => json!({ "success": false, "error": e }),
    }
}

// ─── Photos ─────────────────────────────────────────────────────────────────

pub async fn fetch_user_photos(username: &str, skip: i64, take: i64) -> Value {
    let username = username.trim();
    if !valid_username(username) {
        return json!({ "success": false, "error": "Invalid player." });
    }
    photos(&format!("player={}", enc(&username.to_lowercase())), skip, take).await
}

pub async fn fetch_room_photos(room_id: &str, skip: i64, take: i64) -> Value {
    let Ok(id) = room_id.trim().parse::<i64>() else {
        return json!({ "success": false, "error": "Invalid room id." });
    };
    photos(&format!("room={id}"), skip, take).await
}

pub async fn fetch_recent_photos(skip: i64, take: i64) -> Value {
    photos("", skip, take).await
}

async fn photos(params: &str, skip: i64, take: i64) -> Value {
    match paged("/web/community/photos", params, skip, take, PHOTOS_PAGE).await {
        Ok((rows, more)) => envelope(rows.iter().map(photo_row).collect(), skip, more),
        Err(e) => json!({ "success": false, "error": e }),
    }
}

// ─── Players online ─────────────────────────────────────────────────────────

pub async fn get_player_count() -> Value {
    match crate::receos::web_status().await {
        Ok(v) => match v["online"].as_i64() {
            Some(count) => json!({ "success": true, "count": count }),
            None => json!({ "success": false, "error": "Rec EOS didn't say how many are online." }),
        },
        Err(e) => json!({ "success": false, "error": e }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_are_built_only_for_real_names() {
        assert_eq!(
            image_url("7c2ee9c5e3dd16632d5741593bd5a7df"),
            "https://api.rec-eos.com/files/7c2ee9c5e3dd16632d5741593bd5a7df"
        );
        assert_eq!(image_url("DefaultProfileImage"), "");
        assert_eq!(image_url(""), "");
        assert_eq!(image_url("../../admin/secret-file-name"), "");
    }

    #[test]
    fn a_built_in_room_row_uses_the_games_picture() {
        let dir = std::env::temp_dir().join(format!("receos-room-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("RecCenter.jpg"), [0xFF, 0xD8, 0xFF]).unwrap();
        let row = built_in_row("RecCenter", 3, Some(&dir));
        assert_eq!(row["Name"], "RecCenter");
        assert_eq!(row["LivePlayers"], 3);
        assert_eq!(row["RoomId"], Value::Null);
        assert_eq!(row["ThumbUrl"], "data:image/jpeg;base64,/9j/");
        // No picture (or no game): the Rec EOS pattern, never a web address.
        assert_eq!(built_in_row("Paintball", 1, Some(&dir))["ThumbUrl"], "./assets/receos-pattern.jpg");
        assert_eq!(built_in_row("Paintball", 1, None)["ThumbUrl"], "./assets/receos-pattern.jpg");
        std::fs::remove_dir_all(&dir).ok();
        // Dorms are never one of these.
        assert!(!BUILT_IN_ROOMS.iter().any(|n| n.eq_ignore_ascii_case("dorm") || n.eq_ignore_ascii_case("dormroom")));
    }

    #[test]
    fn usernames_are_checked_before_they_go_in_a_path() {
        assert!(valid_username("tavindagoat"));
        assert!(!valid_username("a/b"));
        assert!(!valid_username(".."));
        assert!(!valid_username("ab"));
    }

    #[test]
    fn a_room_row_reads_the_api_shape() {
        let r = json!({"room_id": 1000206, "name": "RockBottom", "description": "d", "image_name": "9ec01fd5ee2ffc194eaa53361374e4e5",
            "tags": "[\"pvp\",\"art\"]", "cheers": 1, "visits": 3, "created_at": "2026-10-17T20:28:12.927Z",
            "username": "tavindagoat", "display_name": "Tavin", "profile_image": "DefaultProfileImage", "capacity": 12});
        let row = room_row(&r);
        assert_eq!(row["RoomId"], 1000206);
        assert_eq!(row["CreatorUsername"], "tavindagoat");
        assert_eq!(row["Tags"], json!(["pvp", "art"]));
        assert_eq!(row["CreatorAvatarUrl"], "");
        // An older server says nothing about players: no badge, not "0".
        assert_eq!(row["LivePlayers"], Value::Null);
        let mut busy = r.clone();
        busy["players"] = json!(4);
        assert_eq!(room_row(&busy)["LivePlayers"], 4);
        assert_eq!(room_row(&busy)["ActivePlayerCount"], 4);
    }

    #[test]
    fn the_envelope_says_when_more_follow() {
        let e = envelope(vec![json!(1), json!(2)], 10, true);
        assert_eq!(e["data"]["TotalResults"], 13);
        assert_eq!(e["data"]["TotalKnown"], false);
        let e = envelope(vec![json!(1)], 0, false);
        assert_eq!(e["data"]["TotalResults"], 1);
        assert_eq!(e["data"]["TotalKnown"], true);
    }
}
