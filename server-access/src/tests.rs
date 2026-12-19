use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

fn credentials() -> Result<Credentials, AccessError> {
    Credentials::from_values([
        Some("wss://camera.example".into()),
        Some("key".into()),
        Some("secret".into()),
    ])
}

fn claims(token: &str) -> Result<Value, Box<dyn std::error::Error>> {
    let payload = token.split('.').nth(1).ok_or("JWT payload missing")?;
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?)
}

#[test]
fn tokens_enforce_roles_room_identity_and_lifetime() -> Result<(), Box<dyn std::error::Error>> {
    let credentials = credentials()?;
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    for (lifetime, seconds) in [
        (CameraLifetime::CameraInvite, 3600),
        (CameraLifetime::Server, 43_200),
    ] {
        let claims = claims(
            &credentials
                .camera_access("server-test", "front", lifetime)?
                .token,
        )?;
        assert_eq!(claims["sub"], "front");
        assert_eq!(claims["iss"], "key");
        assert_eq!(
            claims["video"],
            json!({"roomJoin":true,"room":"server-test","canPublish":true,"canPublishSources":["camera"],"canSubscribe":false,"canPublishData":false})
        );
        assert_eq!(
            claims["exp"].as_u64().ok_or("expiration missing")?
                - claims["nbf"].as_u64().ok_or("start missing")?,
            seconds
        );
        assert!(claims["nbf"].as_u64().ok_or("start missing")? >= before);
    }
    for (role, prefix, seconds) in [
        (WatcherRole::Viewer, "viewer-", 3600),
        (WatcherRole::Model, "model-", 3600),
        (WatcherRole::Recorder, "recorder-", 43_200),
    ] {
        let claims = claims(&credentials.watcher_access("server-test", role)?.token)?;
        let identity = claims["sub"].as_str().ok_or("identity missing")?;
        assert!(
            identity.starts_with(prefix),
            "{identity} should carry role {role:?}"
        );
        assert_eq!(
            claims["video"],
            json!({"roomJoin":true,"room":"server-test","canPublish":false,"canSubscribe":true,"canPublishData":false,"hidden":true})
        );
        assert_eq!(
            claims["exp"].as_u64().ok_or("expiration missing")?
                - claims["nbf"].as_u64().ok_or("start missing")?,
            seconds
        );
    }
    assert!(
        credentials
            .camera_access("room", "../bad", CameraLifetime::Server)
            .is_err()
    );
    Ok(())
}

#[test]
fn independent_viewers_and_servers_have_distinct_identities()
-> Result<(), Box<dyn std::error::Error>> {
    let credentials = credentials()?;
    let room = new_room_name();
    let mut identities = std::collections::BTreeSet::new();
    for _ in 0..3 {
        let token = credentials
            .watcher_access(&room, WatcherRole::Viewer)?
            .token;
        identities.insert(
            claims(&token)?["sub"]
                .as_str()
                .ok_or("identity missing")?
                .to_owned(),
        );
    }
    assert_eq!(
        identities.len(),
        3,
        "overlapping viewer sessions need distinct identities: {identities:?}"
    );
    let rooms = std::collections::BTreeSet::from([room, new_room_name(), new_room_name()]);
    assert_eq!(
        rooms.len(),
        3,
        "different servers need independent room names: {rooms:?}"
    );
    Ok(())
}

#[test]
fn credentials_report_all_missing_values_and_distinguish_cameras_off() {
    let Err(error) = Credentials::from_values([None, Some(String::new()), None]) else {
        panic!("missing credentials accepted");
    };
    assert_eq!(
        error.to_string(),
        "Set LiveKit credentials: LIVEKIT_URL, LIVEKIT_API_KEY, LIVEKIT_API_SECRET"
    );
    assert!(matches!(error, AccessError::MissingCredentials(missing) if missing == VARIABLES));
    assert!(matches!(
        CameraConfiguration::from_credentials(Credentials::from_values([None, None, None])),
        Ok(CameraConfiguration::Off { .. })
    ));
    assert!(
        matches!(CameraConfiguration::from_credentials(Credentials::from_values([Some("url".into()),None,None])), Err(AccessError::MissingCredentials(missing)) if missing == ["LIVEKIT_API_KEY", "LIVEKIT_API_SECRET"])
    );
}

#[test]
fn invites_are_refused_for_servers_a_browser_cannot_join() -> Result<(), Box<dyn std::error::Error>>
{
    for server_url in [
        "ws://127.0.0.1:7880",
        "wss://localhost:7880",
        "ws://[::1]:7880",
        "ws://192.168.1.20:7880",
    ] {
        let credentials = Credentials::from_values([
            Some(server_url.into()),
            Some("key".into()),
            Some("secret".into()),
        ])?;
        let refusal = credentials.camera_invite("server-test", "front", "https://camera.example/");
        assert!(
            matches!(refusal, Err(AccessError::CameraCannotReachServer(_))),
            "{server_url} should be refused"
        );
    }
    Ok(())
}

#[test]
fn invite_fragment_carries_the_server_url_and_token() -> Result<(), Box<dyn std::error::Error>> {
    let invite = credentials()?.camera_invite(
        "server-test",
        "front",
        "https://server.example/camera.html?theme=dark",
    )?;
    assert_eq!(invite.camera_name, "front");
    let url = url::Url::parse(&invite.url)?;
    assert_eq!(url.query(), Some("theme=dark"));
    let fragment: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(url.fragment().ok_or("fragment missing")?.as_bytes())
            .into_owned()
            .collect();
    assert_eq!(
        fragment.get("url").ok_or("server URL missing")?,
        "wss://camera.example"
    );
    let token = fragment.get("token").ok_or("token missing")?;
    assert!(
        !url.as_str()
            .split('#')
            .next()
            .ok_or("URL missing")?
            .contains(token)
    );
    assert_eq!(invite.token, *token);
    assert_eq!(invite.server_url, fragment["url"]);
    assert_eq!(claims(token)?["sub"], "front");
    Ok(())
}

#[test]
fn environment_overrides_saved_project_as_a_complete_set() -> Result<(), Box<dyn std::error::Error>>
{
    let home = tempfile::tempdir()?;
    let configuration_directory = home.path().join(".livekit");
    std::fs::create_dir(&configuration_directory)?;
    std::fs::write(
        configuration_directory.join("cli-config.yaml"),
        "projects:\n  - {name: cloud, url: 'wss://cloud.example', api_key: saved, api_secret: secret}\n",
    )?;
    let home = Some(home.path());
    let blank = ["", " ", ""].map(|value| Some(value.to_owned()));
    assert_eq!(Credentials::resolve(blank, home)?.api_key, "saved");
    let explicit =
        ["ws://localhost", "explicit", "local-secret"].map(|value| Some(value.to_owned()));
    assert_eq!(Credentials::resolve(explicit, home)?.api_key, "explicit");
    assert!(
        matches!(Credentials::resolve([None, Some("explicit".into()), None], home),
        Err(AccessError::MissingCredentials(missing)) if missing == ["LIVEKIT_URL", "LIVEKIT_API_SECRET"])
    );
    Ok(())
}

#[test]
fn shared_viewer_grants_bind_revocation_to_short_lived_room_subscribers()
-> Result<(), Box<dyn std::error::Error>> {
    let cloud = Credentials::from_values([
        Some("wss://project.livekit.cloud".into()),
        Some("key".into()),
        Some("secret".into()),
    ])?;
    let cloud_https = Credentials::from_values([
        Some("https://project.livekit.cloud".into()),
        Some("key".into()),
        Some("secret".into()),
    ])?;
    assert!(cloud_https.supports_viewer_revocation());
    assert!(cloud.supports_viewer_revocation());
    assert!(!credentials()?.supports_viewer_revocation());
    for room in ["controller", "shared-camera"] {
        let claims = claims(
            &cloud
                .revocable_viewer_access(room, "workspace-viewer")?
                .token,
        )?;
        assert_eq!(claims["sub"], "workspace-viewer");
        assert_eq!(claims["video"]["room"], room);
        assert_eq!(claims["video"]["canPublish"], false);
        assert_eq!(claims["video"]["canSubscribe"], true);
        assert_eq!(
            claims["exp"].as_u64().ok_or("expiration missing")?
                - claims["nbf"].as_u64().ok_or("start missing")?,
            30
        );
    }
    Ok(())
}
