//! Blocking JNI facade over one process-wide Tokio runtime. Java owns reader/writer threads;
//! each stream has independent async read/write locks. Handle tables own Arcs, never raw pointers:
//! closing a connection removes its handle and aborts all pending I/O, including a losing dial.
mod video;

use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JString, JValue};
use jni::sys::{jbyteArray, jint, jlong, jlongArray};
use jni::{JNIEnv, JavaVM};
use quinn::crypto::rustls::QuicClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::ResolvesClientCert;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureAlgorithm, SignatureScheme};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

type Result<T> = std::result::Result<T, String>;
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("sill-quic")
            .enable_all()
            .build()
            .expect("QUIC runtime")
    })
}
#[derive(Default)]
struct State {
    endpoint: Option<quinn::Endpoint>,
    connection: Option<quinn::Connection>,
    sends: HashMap<i64, Arc<AsyncMutex<quinn::SendStream>>>,
    recvs: HashMap<i64, Arc<AsyncMutex<quinn::RecvStream>>>,
}
#[derive(Default)]
struct Link {
    state: Mutex<State>,
    cancelled: AtomicBool,
    video: Mutex<video::Reassembler>,
}
static NEXT: AtomicI64 = AtomicI64::new(1);
fn links() -> &'static Mutex<HashMap<i64, Arc<Link>>> {
    static LINKS: OnceLock<Mutex<HashMap<i64, Arc<Link>>>> = OnceLock::new();
    LINKS.get_or_init(Mutex::default)
}
fn link(id: i64) -> Result<Arc<Link>> {
    links()
        .lock()
        .unwrap()
        .get(&id)
        .cloned()
        .ok_or("other: connection closed".into())
}
fn connection(l: &Link) -> Result<quinn::Connection> {
    l.state
        .lock()
        .unwrap()
        .connection
        .clone()
        .ok_or("other: not connected".into())
}
fn fail(env: &mut JNIEnv, e: String) {
    // Preserve a pending Java exception (notably allocation failures). FindClass/ThrowNew
    // with one pending is invalid under CheckJNI. On a failed check, leave Java alone too.
    if matches!(env.exception_check(), Ok(false)) {
        let _ = env.throw_new("me/saffer/sill/android/net/QuicException", e);
    }
}

#[derive(Debug)]
struct KeystoreKey {
    vm: Arc<JavaVM>,
    signer: Arc<GlobalRef>,
}
impl SigningKey for KeystoreKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
            .then(|| {
                Box::new(Self {
                    vm: self.vm.clone(),
                    signer: self.signer.clone(),
                }) as Box<dyn Signer>
            })
    }
    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}
impl Signer for KeystoreKey {
    fn sign(&self, message: &[u8]) -> std::result::Result<Vec<u8>, TlsError> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|e| TlsError::General(e.to_string()))?;
        // No FindClass on a native worker. The callback object was retained on the Java dial thread.
        let result = env.with_local_frame(8, |env| -> jni::errors::Result<Vec<u8>> {
            let bytes = env.byte_array_from_slice(message)?;
            let sig = env
                .call_method(
                    self.signer.as_obj(),
                    "sign",
                    "([B)[B",
                    &[JValue::Object(&bytes)],
                )?
                .l()?;
            env.convert_byte_array(JByteArray::from(sig))
        });
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result.map_err(|e| TlsError::General(format!("Keystore signing failed: {e}")))
    }
    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP256_SHA256
    }
}
#[derive(Debug)]
struct ClientCert(Arc<CertifiedKey>);
impl ResolvesClientCert for ClientCert {
    fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
    fn has_certs(&self) -> bool {
        true
    }
}
#[derive(Debug)]
struct Pin {
    expected: Vec<u8>,
    mismatch: Arc<AtomicBool>,
    algs: WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        let (_, cert) = x509_parser::parse_x509_certificate(cert.as_ref())
            .map_err(|_| TlsError::General("invalid certificate".into()))?;
        // Same canonical P-256 SPKI as crypto/Spki; names, dates and the self-signature aren't trust.
        let spki = cert.public_key();
        let prefix = [
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
            0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
        ];
        let valid = spki.raw.len() == 91 && spki.raw.starts_with(&prefix) && spki.raw[26] == 4;
        let hash = ring::digest::digest(&ring::digest::SHA256, spki.raw);
        if valid && hash.as_ref() == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            self.mismatch.store(true, Ordering::SeqCst);
            Err(TlsError::General("SPKI pin mismatch".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.algs)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_create(
    _: JNIEnv,
    _: JClass,
) -> jlong {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    links()
        .lock()
        .unwrap()
        .insert(id, Arc::new(Link::default()));
    id
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_connect(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    host: JString,
    port: jint,
    alpn: JString,
    pin: JByteArray,
    cert: JByteArray,
    signer: JObject,
    timeout_ms: jint,
    idle_ms: jint,
) {
    let result = (|| -> Result<()> {
        let l = link(id)?;
        let host: String = env.get_string(&host).map_err(|e| e.to_string())?.into();
        let alpn: String = env.get_string(&alpn).map_err(|e| e.to_string())?.into();
        let pin = env.convert_byte_array(pin).map_err(|e| e.to_string())?;
        let cert = env.convert_byte_array(cert).map_err(|e| e.to_string())?;
        if pin.len() != 32 || !(1..=65535).contains(&port) || timeout_ms <= 0 || idle_ms <= 0 {
            return Err("other: invalid dial arguments".into());
        }
        let key = KeystoreKey {
            vm: Arc::new(env.get_java_vm().map_err(|e| e.to_string())?),
            signer: Arc::new(env.new_global_ref(signer).map_err(|e| e.to_string())?),
        };
        let mismatch = Arc::new(AtomicBool::new(false));
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(Pin {
            expected: pin,
            mismatch: mismatch.clone(),
            algs: provider.signature_verification_algorithms,
        });
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_cert_resolver(Arc::new(ClientCert(Arc::new(CertifiedKey::new(
                vec![CertificateDer::from(cert)],
                Arc::new(key),
            )))));
        tls.alpn_protocols = vec![alpn.as_bytes().to_vec()];
        tls.enable_early_data = false;
        tls.resumption = rustls::client::Resumption::disabled();
        let mut config = quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(tls).map_err(|e| e.to_string())?,
        ));
        let mut transport = quinn::TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(1)));
        transport.max_idle_timeout(Some(
            Duration::from_millis(idle_ms as u64)
                .try_into()
                .map_err(|e| format!("{e}"))?,
        ));
        transport.datagram_receive_buffer_size(Some(8 * 1024 * 1024));
        transport.datagram_send_buffer_size(256 * 1024);
        // One, never zero: Network.framework's accepted group stays "waiting, network is down"
        // (no host stream can be opened, no peer certificate read) while the peer grants it no
        // bidirectional stream. The host opens none; a stream it did open is refused by channel.
        transport.max_concurrent_bidi_streams(1u32.into());
        transport.max_concurrent_uni_streams(8u32.into());
        config.transport_config(Arc::new(transport));
        runtime().block_on(async {
            tokio::time::timeout(Duration::from_millis(timeout_ms as u64), async {
                let target = tokio::net::lookup_host((host.as_str(), port as u16))
                    .await
                    .map_err(|e| format!("other: DNS: {e}"))?
                    .next()
                    .ok_or("other: no address")?;
                let bind = if target.is_ipv6() {
                    "[::]:0"
                } else {
                    "0.0.0.0:0"
                };
                let mut endpoint = quinn::Endpoint::client(bind.parse().unwrap())
                    .map_err(|e| format!("other: {e}"))?;
                endpoint.set_default_client_config(config);
                {
                    let mut state = l.state.lock().unwrap();
                    if l.cancelled.load(Ordering::SeqCst) {
                        return Err("other: cancelled".into());
                    }
                    state.endpoint = Some(endpoint.clone());
                }
                let connecting = endpoint
                    .connect(target, "sill")
                    .map_err(|e| format!("other: {e}"))?;
                let conn = connecting.await.map_err(|e| {
                    let kind = if mismatch.load(Ordering::SeqCst) {
                        "pin"
                    } else {
                        match e {
                            quinn::ConnectionError::TimedOut => "timeout",
                            quinn::ConnectionError::ConnectionClosed(_) => "refused",
                            _ => "other",
                        }
                    };
                    format!("{kind}: {e}")
                })?;
                let protocol = conn
                    .handshake_data()
                    .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                    .and_then(|d| d.protocol);
                if protocol.as_deref() != Some(alpn.as_bytes()) {
                    return Err("other: wrong ALPN".into());
                }
                let mut state = l.state.lock().unwrap();
                if l.cancelled.load(Ordering::SeqCst) {
                    conn.close(0u32.into(), b"cancelled");
                    return Err("other: cancelled".into());
                }
                state.connection = Some(conn);
                Ok(())
            })
            .await
            .map_err(|_| "timeout: QUIC handshake".to_string())?
        })
    })();
    if let Err(e) = result {
        fail(&mut env, e);
    }
}

// Opens control first (1, bi), then input (2, uni). Writing the channel makes a lazily opened
// QUIC stream visible to the peer. The control receive side begins directly at its message header.
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_open(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    channel: jint,
    timeout_ms: jint,
) -> jlong {
    let result = (|| -> Result<i64> {
        let l = link(id)?;
        let c = connection(&l)?;
        runtime().block_on(async {
            let (mut send, recv) =
                tokio::time::timeout(Duration::from_millis(timeout_ms.max(1) as u64), async {
                    Ok::<_, String>(match channel {
                        1 => {
                            let (s, r) = c.open_bi().await.map_err(|e| e.to_string())?;
                            (s, Some(r))
                        }
                        2 => (c.open_uni().await.map_err(|e| e.to_string())?, None),
                        _ => return Err("other: invalid outgoing channel".into()),
                    })
                })
                .await
                .map_err(|_| "timeout: opening QUIC stream".to_string())??;
            send.set_priority(if channel == 2 { 2 } else { 1 })
                .map_err(|e| e.to_string())?;
            tokio::time::timeout(
                Duration::from_millis(timeout_ms.max(1) as u64),
                send.write_all(&[channel as u8]),
            )
            .await
            .map_err(|_| "timeout: writing QUIC channel".to_string())?
            .map_err(|e| e.to_string())?;
            let stream = NEXT.fetch_add(1, Ordering::Relaxed);
            let mut s = l.state.lock().unwrap();
            s.sends.insert(stream, Arc::new(AsyncMutex::new(send)));
            if let Some(r) = recv {
                s.recvs.insert(stream, Arc::new(AsyncMutex::new(r)));
            }
            Ok(stream)
        })
    })();
    match result {
        Ok(v) => v,
        Err(e) => {
            fail(&mut env, e);
            0
        }
    }
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_accept(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jlong {
    let result = (|| -> Result<i64> {
        let l = link(id)?;
        let c = connection(&l)?;
        // Register immediately; channel reading happens on that stream's Java reader so a stalled
        // stream preface can't stop the accept loop or other lanes. Java consumes ONE byte.
        let recv = runtime()
            .block_on(c.accept_uni())
            .map_err(|e| e.to_string())?;
        let stream = NEXT.fetch_add(1, Ordering::Relaxed);
        l.state
            .lock()
            .unwrap()
            .recvs
            .insert(stream, Arc::new(AsyncMutex::new(recv)));
        Ok(stream)
    })();
    match result {
        Ok(v) => v,
        Err(e) => {
            fail(&mut env, e);
            0
        }
    }
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_read(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    stream: jlong,
    max: jint,
) -> jbyteArray {
    let result = (|| -> Result<Option<Vec<u8>>> {
        let l = link(id)?;
        let r = l
            .state
            .lock()
            .unwrap()
            .recvs
            .get(&stream)
            .cloned()
            .ok_or("other: stream closed")?;
        let mut buf = vec![0; max.clamp(1, 256 * 1024) as usize];
        let n = runtime()
            .block_on(async { r.lock().await.read(&mut buf).await })
            .map_err(|e| e.to_string())?;
        Ok(n.map(|n| {
            buf.truncate(n);
            buf
        }))
    })();
    match result {
        Ok(Some(v)) => match env.byte_array_from_slice(&v) {
            Ok(a) => a.into_raw(),
            Err(e) => {
                fail(&mut env, e.to_string());
                std::ptr::null_mut()
            }
        },
        Ok(None) => std::ptr::null_mut(),
        Err(e) => {
            fail(&mut env, e);
            std::ptr::null_mut()
        }
    }
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_write(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
    stream: jlong,
    bytes: JByteArray,
) {
    let result = (|| -> Result<()> {
        let l = link(id)?;
        let s = l
            .state
            .lock()
            .unwrap()
            .sends
            .get(&stream)
            .cloned()
            .ok_or("other: stream closed")?;
        let bytes = env.convert_byte_array(bytes).map_err(|e| e.to_string())?;
        runtime()
            .block_on(async { s.lock().await.write_all(&bytes).await })
            .map_err(|e| e.to_string())
    })();
    if let Err(e) = result {
        fail(&mut env, e);
    }
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_stats(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jlongArray {
    let result = link(id).and_then(|l| connection(&l)).map(|c| {
        let s = c.stats();
        [
            c.rtt().as_millis() as i64,
            s.udp_tx.bytes as i64,
            s.udp_rx.bytes as i64,
            s.path.lost_packets as i64,
            s.path.sent_packets as i64,
        ]
    });
    match result {
        Ok(v) => match env.new_long_array(5).and_then(|a| {
            env.set_long_array_region(&a, 0, &v)?;
            Ok(a)
        }) {
            Ok(a) => a.into_raw(),
            Err(e) => {
                fail(&mut env, e.to_string());
                std::ptr::null_mut()
            }
        },
        Err(e) => {
            fail(&mut env, e);
            std::ptr::null_mut()
        }
    }
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_releaseStream(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    stream: jlong,
) {
    if let Ok(l) = link(id) {
        let mut s = l.state.lock().unwrap();
        s.sends.remove(&stream);
        s.recvs.remove(&stream);
    }
}
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_close(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    if let Some(l) = links().lock().unwrap().remove(&id) {
        l.cancelled.store(true, Ordering::SeqCst);
        let mut s = l.state.lock().unwrap();
        if let Some(c) = s.connection.take() {
            c.close(0u32.into(), b"closed");
        }
        if let Some(e) = s.endpoint.take() {
            e.close(0u32.into(), b"closed");
        }
        s.sends.clear();
        s.recvs.clear();
    }
}

fn video_now_us() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

/// One consumer per connection. null = poll timeout; empty = request keyframe; otherwise
/// the complete token/ref/messages unit. All timers keep running even if no datagram arrives.
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_readVideo(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jbyteArray {
    let result = (|| -> Result<Option<Vec<u8>>> {
        let l = link(id)?;
        let c = connection(&l)?;
        runtime().block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(5);
            loop {
                let (fb, event) = {
                    let mut v = l.video.lock().unwrap();
                    let now_us = video_now_us();
                    v.advance_us(now_us);
                    (v.maybe_feedback(now_us), v.pop())
                };
                if let Some(bytes) = fb {
                    let _ = c.send_datagram(bytes.into());
                }
                if let Some(event) = event {
                    return Ok(Some(match event {
                        video::Event::Frame(unit) => unit,
                        video::Event::Loss => Vec::new(),
                    }));
                }
                match tokio::time::timeout_at(deadline, c.read_datagram()).await {
                    Ok(Ok(bytes)) => l.video.lock().unwrap().push_us(&bytes, video_now_us()),
                    Ok(Err(e)) => return Err(e.to_string()),
                    Err(_) => {
                        let fb = {
                            let mut v = l.video.lock().unwrap();
                            let now_us = video_now_us();
                            v.advance_us(now_us);
                            v.maybe_feedback(now_us)
                        };
                        if let Some(bytes) = fb {
                            let _ = c.send_datagram(bytes.into());
                        }
                        return Ok(None);
                    }
                }
            }
        })
    })();
    match result {
        Ok(Some(v)) => match env.byte_array_from_slice(&v) {
            Ok(a) => a.into_raw(),
            Err(e) => {
                fail(&mut env, e.to_string());
                std::ptr::null_mut()
            }
        },
        Ok(None) => std::ptr::null_mut(),
        Err(e) => {
            fail(&mut env, e);
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_videoCounters(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jlongArray {
    let result = link(id).map(|l| {
        let s = l.video.lock().unwrap().take_counters();
        [
            s.completed as i64,
            s.parity as i64,
            s.lost as i64,
            s.expected as i64,
            s.received as i64,
            s.reports as i64,
            s.fb_bytes as i64,
            s.nacks as i64,
            s.recov as i64,
            s.key_end as i64,
            (s.wait_us / 1000) as i64,
        ]
    });
    match result {
        Ok(v) => match env.new_long_array(v.len() as i32).and_then(|a| {
            env.set_long_array_region(&a, 0, &v)?;
            Ok(a)
        }) {
            Ok(a) => a.into_raw(),
            Err(e) => {
                fail(&mut env, e.to_string());
                std::ptr::null_mut()
            }
        },
        Err(e) => {
            fail(&mut env, e);
            std::ptr::null_mut()
        }
    }
}

/// The negotiated generation (from the first window list); below 3 the reassembler is step 2's.
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_setVideoGeneration(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    generation: jint,
) {
    if let Ok(l) = link(id) {
        l.video.lock().unwrap().set_generation(generation.max(0) as u32);
    }
}

/// Generation 3 waits that ended since the last call: [loss frame, 1 = recovery / 0 = keyframe,
/// wait ms] per wait. TEST ONLY log line in Kotlin.
#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_videoWaits(
    mut env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jlongArray {
    let v: Vec<i64> = match link(id) {
        Ok(l) => l
            .video
            .lock()
            .unwrap()
            .take_wait_ends()
            .into_iter()
            .flat_map(|w| [w.loss as i64, i64::from(w.recovery), (w.wait_us / 1000) as i64])
            .collect(),
        Err(e) => {
            fail(&mut env, e);
            return std::ptr::null_mut();
        }
    };
    match env.new_long_array(v.len() as i32).and_then(|a| {
        env.set_long_array_region(&a, 0, &v)?;
        Ok(a)
    }) {
        Ok(a) => a.into_raw(),
        Err(e) => {
            fail(&mut env, e.to_string());
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_saffer_sill_android_net_QuicNative_sendDatagram(
    env: JNIEnv,
    _: JClass,
    id: jlong,
    bytes: JByteArray,
) {
    // Copies and moves are best-effort, including teardown and unavailable datagrams.
    let Ok(bytes) = env.convert_byte_array(bytes) else {
        return;
    };
    if bytes.len() > 1100 || !matches!(bytes.first(), Some(5 | 6)) {
        return;
    }
    if let Ok(c) = link(id).and_then(|l| connection(&l)) {
        let _ = c.send_datagram(bytes.into());
    }
}
