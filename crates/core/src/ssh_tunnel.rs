//! Minimal SSH local port-forward tunnel for TCP services.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use ssh2::Session;

use crate::error::{CoreError, CoreResult};
use crate::profile::{SshAuth, SshTunnelConfig};

pub struct SshTunnel {
    pub local_port: u16,
    stop: Arc<AtomicBool>,
}

impl SshTunnel {
    pub fn stop_flag(&self) -> Arc<AtomicBool> { self.stop.clone() }
}

impl Drop for SshTunnel {
    fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); }
}

pub fn start_ssh_tunnel(
    cfg: &SshTunnelConfig,
    remote_host: &str,
    remote_port: u16,
    ssh_password: Option<&str>,
) -> CoreResult<SshTunnel> {
    let listener = TcpListener::bind(("127.0.0.1", cfg.local_port.unwrap_or(0)))
        .map_err(|e| CoreError::InvalidProfile(format!("ssh tunnel bind failed: {e}")))?;
    listener.set_nonblocking(true).ok();
    let local_port = listener.local_addr().map_err(|e| CoreError::InvalidProfile(e.to_string()))?.port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let cfg = cfg.clone();
    let remote_host = remote_host.to_string();
    let ssh_password = ssh_password.map(str::to_owned);
    thread::spawn(move || {
        while !stop2.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut local, _)) => {
                    let cfg = cfg.clone();
                    let remote_host = remote_host.clone();
                    let stop3 = stop2.clone();
                    let ssh_password = ssh_password.clone();
                    thread::spawn(move || {
                        let _ = handle_conn(
                            &cfg,
                            &remote_host,
                            remote_port,
                            &mut local,
                            &stop3,
                            ssh_password.as_deref(),
                        );
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    });
    Ok(SshTunnel { local_port, stop })
}

fn handle_conn(
    cfg: &SshTunnelConfig,
    remote_host: &str,
    remote_port: u16,
    local: &mut TcpStream,
    stop: &AtomicBool,
    ssh_password: Option<&str>,
) -> CoreResult<()> {
    let tcp = TcpStream::connect((cfg.host.as_str(), cfg.port))
        .map_err(|e| CoreError::InvalidProfile(format!("ssh connect failed: {e}")))?;
    let mut sess = Session::new().map_err(|e| CoreError::InvalidProfile(e.to_string()))?;
    sess.set_tcp_stream(tcp);
    sess.handshake().map_err(|e| CoreError::InvalidProfile(format!("ssh handshake failed: {e}")))?;
    match &cfg.auth {
        SshAuth::PrivateKey { path, passphrase_key: _ } => {
            sess.userauth_pubkey_file(&cfg.username, None, std::path::Path::new(path), None)
                .map_err(|e| CoreError::InvalidProfile(format!("ssh key auth failed: {e}")))?;
        }
        SshAuth::Password { .. } => {
            let password = ssh_password.ok_or_else(|| {
                CoreError::InvalidProfile("ssh password auth requires a secret".to_string())
            })?;
            sess.userauth_password(&cfg.username, password)
                .map_err(|e| CoreError::InvalidProfile(format!("ssh password auth failed: {e}")))?;
        }
    }
    if !sess.authenticated() { return Err(CoreError::InvalidProfile("ssh auth failed".to_string())); }
    let mut channel = sess.channel_direct_tcpip(remote_host, remote_port, None)
        .map_err(|e| CoreError::InvalidProfile(format!("ssh channel failed: {e}")))?;
    local.set_nonblocking(true).ok();
    sess.set_blocking(false);
    let mut buf = [0u8; 8192];
    let mut buf2 = [0u8; 8192];
    while !stop.load(Ordering::Relaxed) {
        match local.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => { let _ = channel.write_all(&buf[..n]); let _ = channel.flush(); }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
        match channel.read(&mut buf2) {
            Ok(0) => break,
            Ok(n) => { let _ = local.write_all(&buf2[..n]); let _ = local.flush(); }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = channel.close();
    Ok(())
}
