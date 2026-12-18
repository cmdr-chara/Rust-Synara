//! Local stdio bridge. Only the running app owns orchestration and SQLite.
//! Each request reconnects so a client can survive desktop restarts. The
//! private socket avoids publishing a second network endpoint.
use crate::{
    host_secrets,
    provider_cache::{hash_external_mcp_secret as digest, random_opaque},
    server_secrets, todo,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

mod gateway;
mod tasks;

type Result<T> = std::result::Result<T, String>;
const KEY: &str = "external-mcp-client-key";
const INVALID: &str = "Connection not paired, revoked or expired.";
const PAIR_ERROR: &str = "The pairing code is invalid, expired or already used.";
const MAX_FRAME: u64 = 2 * 1024 * 1024;

fn socket() -> io::Result<PathBuf> {
    // Darwin limits sun_path to 104 bytes. Profile paths can be much longer.
    let home = fs::canonicalize(todo::state_dir())?;
    let hash = digest(&home.to_string_lossy());
    let path = PathBuf::from(format!("/tmp/synara-mcp-{}", &hash[..32]));
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&path) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(path.join("gateway.sock"))
}

fn credential_name(id: &str) -> String {
    format!("external-mcp-{}", digest(id))
}

pub(crate) fn forget(id: &str) {
    let _ = server_secrets::delete_secret(&credential_name(id));
}

fn key() -> Result<[u8; 32]> {
    server_secrets::get_or_create_secret(KEY)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| "Cannot open the local MCP key.".into())
}

fn credential(id: &str) -> Result<Value> {
    let sealed = server_secrets::get_secret(&credential_name(id))
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(INVALID)?;
    host_secrets::open_host_secret(&key()?, id, KEY, 1, &sealed).map_err(|_| INVALID.into())
}

fn db() -> Result<Connection> {
    crate::orchestration_engine::open_state_rw_pub()
        .map_err(|_| "Cannot access Synara state.".into())
}

fn pair(code: &str) -> Result<Value> {
    let mut conn = db()?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let now = todo::iso_now_ms();
    let id: String = tx
        .query_row(
            "UPDATE external_mcp_pairing_codes SET consumed_at=?2
         WHERE pairing_hash=?1 AND consumed_at IS NULL AND expires_at>?2
         RETURNING integration_id",
            params![digest(code), now],
            |row| row.get(0),
        )
        .map_err(|_| PAIR_ERROR)?;
    let token = random_opaque("syn_mcp_v1_");
    let changed = tx
        .execute(
            "UPDATE external_mcp_integrations SET paired_at=?2,credential_hash=?3
         WHERE integration_id=?1 AND audience='synara.external-mcp' AND paired_at IS NULL
         AND credential_hash IS NULL AND revoked_at IS NULL AND expires_at>?2",
            params![id, now, digest(&token)],
        )
        .map_err(|_| PAIR_ERROR)?;
    if changed != 1 {
        return Err(PAIR_ERROR.into());
    }
    // Persist before committing consumption. If persistence fails the code
    // stays usable, and an uncommitted credential can never authenticate.
    let sealed =
        host_secrets::seal_host_secret(&key()?, &id, KEY, 1, &json!(token)).map_err(|e| e.0)?;
    server_secrets::put_secret(&credential_name(&id), sealed.to_string().as_bytes())
        .map_err(|_| "Cannot save the local MCP credential.")?;
    tx.commit().map_err(|_| "Cannot commit pairing.")?;
    Ok(json!({"integrationId":id}))
}

fn frame(input: &mut impl BufRead, max: u64) -> Result<Option<Value>> {
    let mut bytes = Vec::new();
    let n = input
        .take(max + 1)
        .read_until(b'\n', &mut bytes)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(None);
    }
    if n as u64 > max {
        return Err("MCP message exceeds size limit.".into());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "Invalid MCP message.".into())
}

fn serve(mut stream: UnixStream) -> Result<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let Some(msg) = frame(&mut BufReader::new(&stream), MAX_FRAME + 4096)? else {
        return Ok(());
    };
    let result = if let Some(code) = msg["pair"].as_str() {
        pair(code)
    } else {
        let id = msg["integration"].as_str().ok_or(INVALID)?;
        let hash = digest(msg["credential"].as_str().ok_or(INVALID)?);
        gateway::respond(id, &hash, &msg["request"])
    };
    writeln!(stream, "{}", json!(result)).map_err(|e| e.to_string())
}

pub(crate) fn start() -> io::Result<()> {
    let path = socket()?;
    // The database lifecycle lock guarantees the previous listener is gone.
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_socket())
    {
        fs::remove_file(&path)?;
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    let slots = Arc::new(tokio::sync::Semaphore::new(32));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let Ok(stream) = stream.into_std() else {
                continue;
            };
            if stream.set_nonblocking(false).is_err() {
                continue;
            }
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _ = serve(stream);
            });
        }
    });
    Ok(())
}

fn exchange(msg: &Value) -> Result<Value> {
    let mut stream = socket()
        .and_then(UnixStream::connect)
        .map_err(|_| "Open Synara before connecting.")?;
    stream
        .set_read_timeout(Some(Duration::from_secs(90)))
        .map_err(|e| e.to_string())?;
    writeln!(stream, "{msg}").map_err(|e| e.to_string())?;
    let response = frame(&mut BufReader::new(stream), 16 * 1024 * 1024)?
        .ok_or("Synara closed the connection.")?;
    serde_json::from_value::<Result<Value>>(response)
        .map_err(|_| "Invalid response from Synara.")?
}

pub(crate) fn cli(args: &[String]) -> Result<()> {
    let option = |name: &str| args.windows(2).find(|a| a[0] == name).map(|a| &a[1]);
    match args.first().map(String::as_str) {
        Some("pair") => {
            let code = option("--code").ok_or("Missing --code.")?;
            exchange(&json!({"pair":code}))?;
            println!("Paired with Synara.");
        }
        Some("serve") => {
            let id = option("--integration").ok_or("Missing --integration.")?;
            let token = credential(id)?;
            let mut input = io::stdin().lock();
            let mut output = io::stdout().lock();
            while let Some(request) = frame(&mut input, MAX_FRAME)? {
                let Some(rpc_id) = request.get("id") else {
                    continue;
                };
                let response = exchange(&json!({"integration":id,"credential":token,"request":request}))
                    .unwrap_or_else(|message|json!({"jsonrpc":"2.0","id":rpc_id,"error":{"code":-32001,"message":message}}));
                writeln!(output, "{response}")
                    .and_then(|_| output.flush())
                    .map_err(|e| e.to_string())?;
            }
        }
        _ => return Err("Expected mcp pair or mcp serve.".into()),
    }
    Ok(())
}
