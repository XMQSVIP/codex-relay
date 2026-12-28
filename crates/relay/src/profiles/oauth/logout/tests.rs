use super::*;
use crate::rpc::Rpc;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn credential(account: &str) -> Value {
    let claims = json!({"sub":"test","exp":4102444800u64,"https://api.openai.com/auth":{"chatgpt_account_id":account}});
    let token = format!(
        "e30.{}.signature",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    json!({"tokens":{"access_token":token,"id_token":token,"refresh_token":"synthetic-refresh"}})
}

#[tokio::test]
async fn native_logout_uses_one_rpc_and_always_cleans_the_selected_home() {
    for expected in [
        RemoteLogout::NativeAccepted,
        RemoteLogout::NativeFailed,
        RemoteLogout::NativeUnavailable,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("profiles")).await.unwrap();
        let id = profiles.create("selected").await.unwrap().id;
        let other = profiles.create("other").await.unwrap().id;
        profiles
            .import_credentials(id, credential("selected"))
            .await
            .unwrap();
        profiles
            .import_credentials(other, credential("other"))
            .await
            .unwrap();
        let home = profiles.home(id);
        if expected == RemoteLogout::NativeAccepted {
            std::fs::remove_file(home.join("bridge-auth.json")).unwrap(); // browser login
        }
        std::fs::write(home.join("models_cache.json"), "old catalog").unwrap();
        let (client, server) = tokio::io::duplex(4096);
        let start = async {
            assert!(home.join("auth.json").is_file());
            assert!(profiles.register_inference(id, Default::default()).is_err());
            if expected == RemoteLogout::NativeUnavailable {
                return Err(Error::new("BACKEND_SPAWN", "fixture"));
            }
            let mut backend = Backend::test_backend();
            let (read, write) = tokio::io::split(client);
            backend.rpc = Rpc::from_io(read, write);
            Ok(backend)
        };
        let respond = async {
            if expected == RemoteLogout::NativeUnavailable {
                return;
            }
            let (read, mut write) = tokio::io::split(server);
            let mut lines = BufReader::new(read).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], "account/logout");
            assert_eq!(request["params"], Value::Null);
            let reply = if expected == RemoteLogout::NativeAccepted {
                std::fs::remove_file(home.join("auth.json")).unwrap();
                json!({"id":request["id"],"result":{}})
            } else {
                json!({"id":request["id"],"error":{"code":-32000,"message":"synthetic-refresh"}})
            };
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            assert!(lines.next_line().await.unwrap().is_none());
        };
        let (outcome, ()) = tokio::join!(profiles.logout_with_backend(id, start), respond);
        assert_eq!(outcome.unwrap(), expected);
        for file in [
            "auth.json",
            "bridge-auth.json",
            "bridge-token.json",
            "models_cache.json",
        ] {
            assert!(!home.join(file).exists());
        }
        assert!(profiles.home(other).join("auth.json").is_file());
        assert!(profiles.register_inference(id, Default::default()).is_ok());
        assert!(!profiles.has_worker(id).await);
    }
}

#[tokio::test]
async fn refuses_to_revoke_replaced_or_desktop_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let profiles = Profiles::open(dir.path().join("profiles")).await.unwrap();
    let id = profiles.create("test").await.unwrap().id;
    profiles
        .import_credentials(id, credential("original"))
        .await
        .unwrap();
    let home = profiles.home(id);
    oauth::save(&home.join("auth.json"), &credential("other"))
        .await
        .unwrap();
    assert_eq!(
        profiles.check_native_logout(id).await.unwrap_err().code,
        "OAUTH_IDENTITY_CHANGED"
    );
    let path = home.join("bridge-auth.json");
    let mut binding = oauth::load(&path).await.unwrap();
    binding["mode"] = "desktop".into();
    oauth::save(&path, &binding).await.unwrap();
    assert_eq!(
        profiles.check_native_logout(id).await.unwrap_err().code,
        "INVALID_INPUT"
    );
    assert!(home.join("auth.json").is_file());
}
