//! Taking files out of an Outbox: from wherever it is read (the agent of a
//! running environment, or the shared disk of a stopped one) through the
//! checks for outbound files and the antivirus to the client.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use gse_protocol::agent::MAX_TAKEN_FILE as MAX_FILE;
use gse_protocol::{Reply, send};

use crate::agent::Agent;
use crate::checks;

/// Whether `path` is a plain relative path, as paths below an Outbox are.
pub fn plain(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains('\0'))
}

/// Tells the client on `out` that the Outbox file `path` stays inside.
fn refuse(out: &mut dyn std::io::Write, path: &str, reason: String) -> std::io::Result<()> {
    send(
        out,
        &Reply::Refused {
            path: path.to_owned(),
            reason,
        },
    )
}

/// Files kept in the Outbox, each with why.
pub type Refusals = Vec<(String, String)>;

/// Where a take reads the Outbox from: the agent of a running environment,
/// or the shared disk of a stopped one.
pub trait Source {
    /// Copies the Outbox file at `path` into `to`, refusing more than
    /// `limit` bytes; returns its size.
    fn get(&mut self, path: &str, to: &mut dyn io::Write, limit: u64) -> Result<u64>;
}

impl Source for Agent {
    fn get(&mut self, path: &str, mut to: &mut dyn io::Write, limit: u64) -> Result<u64> {
        Self::get(self, path, &mut to, limit)
    }
}

/// Copies `files` of the Outbox from `source` into `spool`, file by file,
/// past the checks by name, size and content, as the lines a take sends;
/// returns the files that passed and the ones refused.
pub fn spool_files(
    source: &mut dyn Source,
    out: &mut dyn io::Write,
    files: &[gse_protocol::GuestFile],
) -> Result<(Vec<gse_protocol::GuestFile>, Refusals)> {
    let (mut passed, mut refused, mut total) = (Vec::new(), Vec::new(), 0_u64);
    for file in files {
        if passed.len() + refused.len() >= checks::MAX_TAKE_FILES {
            let reason = format!("a take holds at most {} files", checks::MAX_TAKE_FILES);
            refuse(out, &file.path, reason.clone())?;
            refused.push((file.path.clone(), reason));
            continue;
        }
        if let Some(reason) = checks::by_name(&file.path) {
            refuse(out, &file.path, reason.clone())?;
            refused.push((file.path.clone(), reason));
            continue;
        }
        let room = checks::MAX_TAKE.saturating_sub(total);
        let mut forward = checks::Forward::new(out, &file.path, file.size);
        let outcome = source
            .get(&file.path, &mut forward, room.min(MAX_FILE))
            .and_then(|size| Ok((size, forward.finish()?)));
        let (started, verdict) = (forward.started(), forward.refused.take());
        match (outcome, verdict) {
            (Ok((size, ())), None) => {
                passed.push(gse_protocol::GuestFile {
                    path: file.path.clone(),
                    size,
                });
                total += size;
            }
            (Ok(_), Some(reason)) => {
                refuse(out, &file.path, reason.clone())?;
                refused.push((file.path.clone(), reason));
            }
            // The client drops a file refused after it began.
            (Err(e), _) => {
                let reason = if started {
                    format!("it broke off: {e:#}")
                } else {
                    format!("{e:#}")
                };
                refuse(out, &file.path, reason.clone())?;
                refused.push((file.path.clone(), reason));
            }
        }
    }
    Ok((passed, refused))
}

/// What a spool holds, in order.
enum Spooled {
    File { path: String, staged: PathBuf },
    Refused { path: String, reason: String },
}

/// Sends what [`spool_files`] wrote to the file `spool` on to the client on
/// `out`, every file past `scan` first, and removes it; returns how many
/// files went and how many were refused. The files wait in `scratch` (a new
/// folder) while `scan` looks at them; one it finds infected is refused
/// with what it found. A scan that cannot run fails the take.
pub fn hand_over(
    spool: &Path,
    out: &mut impl io::Write,
    scratch: &Path,
    scan: &dyn Fn(&Path) -> Result<Vec<crate::antivirus::Found>>,
) -> Result<(usize, usize)> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use gse_protocol::{Reply, send};
    use std::io::{BufRead as _, Read as _};
    let spooled = File::open(spool);
    fs::remove_file(spool).ok();
    let spooled = spooled.with_context(|| format!("{}", spool.display()))?;
    let staging = scratch.join("files");
    fs::remove_dir_all(scratch).ok();
    fs::create_dir_all(&staging)?;
    fs::set_permissions(scratch, fs::Permissions::from_mode(0o750))?;
    let outcome = (|| {
        let mut entries = Vec::new();
        let mut current: Option<File> = None;
        for line in io::BufReader::new(spooled).lines() {
            match serde_json::from_str::<Reply>(&line?)? {
                Reply::FileStart { path, .. } => {
                    if !plain(&path) {
                        bail!("the spool names the path '{path}'");
                    }
                    let staged = staging.join(&path);
                    if let Some(parent) = staged.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    current = Some(File::create(&staged)?);
                    entries.push(Spooled::File { path, staged });
                }
                Reply::FileChunk { data } => {
                    let bytes = BASE64
                        .decode(data)
                        .context("a spooled chunk is not base64")?;
                    current
                        .as_mut()
                        .context("the spool holds bytes of no file")?
                        .write_all(&bytes)?;
                }
                Reply::Refused { path, reason } => {
                    // A file refused after it began never reaches the client.
                    if let Some(Spooled::File { path: last, staged }) = entries.last()
                        && *last == path
                    {
                        fs::remove_file(staged).ok();
                        entries.pop();
                        current = None;
                    }
                    entries.push(Spooled::Refused { path, reason });
                }
                other => bail!("the spool holds {other:?}"),
            }
        }
        drop(current);
        let found = scan(&staging)?;
        let (mut passed, mut refused) = (0, 0);
        for entry in entries {
            match entry {
                Spooled::File { path, staged } => {
                    if let Some(hit) = found.iter().find(|hit| hit.path == staged) {
                        refused += 1;
                        send(
                            out,
                            &Reply::Refused {
                                path,
                                reason: format!("the antivirus found {}", hit.signature),
                            },
                        )?;
                        continue;
                    }
                    let mut file = File::open(&staged)?;
                    let size = file.metadata()?.len();
                    send(out, &Reply::FileStart { path, size })?;
                    let mut buffer = vec![0; gse_protocol::agent::CHUNK];
                    loop {
                        let read = file.read(&mut buffer)?;
                        if read == 0 {
                            break;
                        }
                        send(
                            out,
                            &Reply::FileChunk {
                                data: BASE64.encode(&buffer[..read]),
                            },
                        )?;
                    }
                    passed += 1;
                }
                Spooled::Refused { path, reason } => {
                    refused += 1;
                    send(out, &Reply::Refused { path, reason })?;
                }
            }
        }
        Ok((passed, refused))
    })();
    fs::remove_dir_all(scratch).ok();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spool_is_handed_over_once() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("outbox.spool");
        fs::write(
            &spool,
            "{\"reply\":\"file-start\",\"path\":\"Screenshots/a.png\",\"size\":8}\n\
             {\"reply\":\"file-chunk\",\"data\":\"cHJvZ3Jlc3M=\"}\n",
        )
        .unwrap();
        let scratch = dir.path().join("scan");
        let mut out = Vec::new();
        let clean = |_: &Path| Ok(Vec::new());
        assert_eq!(
            hand_over(&spool, &mut out, &scratch, &clean).unwrap(),
            (1, 0)
        );
        let replies: Vec<gse_protocol::Reply> = out
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(
            replies,
            [
                gse_protocol::Reply::FileStart {
                    path: "Screenshots/a.png".into(),
                    size: 8
                },
                gse_protocol::Reply::FileChunk {
                    data: "cHJvZ3Jlc3M=".into()
                }
            ]
        );
        assert!(!spool.exists());
        assert!(hand_over(&spool, &mut out, &scratch, &clean).is_err());

        fs::write(
            &spool,
            "{\"reply\":\"file-start\",\"path\":\"bad.dll\",\"size\":3}\n\
             {\"reply\":\"file-chunk\",\"data\":\"YmFk\"}\n\
             {\"reply\":\"refused\",\"path\":\"run.sh\",\"reason\":\"a script\"}\n",
        )
        .unwrap();
        let infected = |staging: &Path| {
            Ok(vec![crate::antivirus::Found {
                path: staging.join("bad.dll"),
                signature: "Win.Trojan.Test".into(),
            }])
        };
        let mut out = Vec::new();
        assert_eq!(
            hand_over(&spool, &mut out, &scratch, &infected).unwrap(),
            (0, 2)
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("the antivirus found Win.Trojan.Test"));
        assert!(!text.contains("file-start"));
        assert!(!scratch.exists());

        fs::write(
            &spool,
            "{\"reply\":\"refused\",\"path\":\"x\",\"reason\":\"y\"}\n",
        )
        .unwrap();
        let broken = |_: &Path| -> Result<Vec<crate::antivirus::Found>> { bail!("no engine") };
        assert!(hand_over(&spool, &mut Vec::new(), &scratch, &broken).is_err());
    }
}
