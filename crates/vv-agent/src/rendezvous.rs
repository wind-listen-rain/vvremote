//! 会合服务器客户端：HTTP 接口（可带访问密钥 MAC）+ 地址反射。

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, TransportAddr};
use reqwest::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;
use vv_proto::api::*;
use vv_proto::auth;

use crate::error::Error;

/// 会合服务器 HTTP 客户端。
///
/// 创建时解析一次服务器地址并固定使用这个 IP：中转地址 = 这个 IP + 服务器分配的端口，
/// 而服务器只接受与 HTTP 请求同一源 IP 的中转包，所以两者必须走同一个地址族/地址。
#[derive(Debug, Clone)]
pub struct Client {
    base: reqwest::Url,
    http: reqwest::Client,
    server_ip: IpAddr,
    key: Option<[u8; 32]>,
}

/// 测试用：把某个主机名解析成指定的地址（模拟动态域名换 IP）。
static HOST_OVERRIDES: std::sync::Mutex<Vec<(String, IpAddr)>> = std::sync::Mutex::new(Vec::new());

/// 测试用，见 [`HOST_OVERRIDES`]。再次设置同一个主机名时替换。
#[doc(hidden)]
pub fn override_host_for_tests(host: &str, ip: IpAddr) {
    let mut g = HOST_OVERRIDES.lock().expect("锁中毒");
    g.retain(|(h, _)| h != host);
    g.push((host.to_string(), ip));
}

fn host_override(host: &str) -> Option<IpAddr> {
    let g = HOST_OVERRIDES.lock().expect("锁中毒");
    g.iter().find(|(h, _)| h == host).map(|(_, ip)| *ip)
}

/// 内部用的请求失败原因。
enum PostError {
    Status(StatusCode, String),
    Other(Error),
}

impl Client {
    /// 解析服务器地址（优先 IPv4）并创建客户端。
    pub async fn new(server: &str, access_key: Option<&str>) -> Result<Self, Error> {
        let base: reqwest::Url = server
            .parse()
            .map_err(|_| Error::InvalidConfig(format!("服务器地址格式不对：{server}")))?;
        if base.scheme() != "http" {
            return Err(Error::InvalidConfig(
                "服务器地址只支持 http:// 形式（会合接口没有 TLS）".into(),
            ));
        }
        let host = base
            .host_str()
            .ok_or_else(|| Error::InvalidConfig("服务器地址缺少主机名".into()))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = base.port_or_known_default().unwrap_or(80);
        let addrs: Vec<SocketAddr> = match host_override(&host) {
            Some(ip) => vec![SocketAddr::new(ip, port)],
            None => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| Error::ServerUnreachable(format!("无法解析 {host}：{e}")))?
                .collect(),
        };
        let chosen = addrs
            .iter()
            .find(|a| a.is_ipv4())
            .or_else(|| addrs.first())
            .copied()
            .ok_or_else(|| Error::ServerUnreachable(format!("无法解析 {host}")))?;
        // iroh 让 reqwest 以 rustls-no-provider 方式编译，构建客户端前必须装好默认加密后端，
        // 否则会 panic（即便我们只用 http://）。重复安装会返回 Err，忽略即可。
        let _ = rustls::crypto::ring::default_provider().install_default();
        // 不自动跟随重定向：我们的服务器从不重定向，被转走多半是网络的登录页（见 `portal_check`）。
        let mut b = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5));
        if host.parse::<IpAddr>().is_err() {
            b = b.resolve(&host, chosen);
        }
        let http = b
            .build()
            .map_err(|e| Error::Network(format!("创建 HTTP 客户端失败：{e}")))?;
        Ok(Self {
            base,
            http,
            server_ip: chosen.ip().to_canonical(),
            key: access_key.filter(|k| !k.is_empty()).map(auth::derive_key),
        })
    }

    /// 本端使用的服务器 IP。
    pub fn server_ip(&self) -> IpAddr {
        self.server_ip
    }

    fn url(&self, path: &str) -> Result<reqwest::Url, Error> {
        self.base
            .join(path)
            .map_err(|e| Error::InvalidConfig(format!("服务器地址格式不对：{e}")))
    }

    fn unreachable(&self, e: reqwest::Error) -> Error {
        Error::ServerUnreachable(format!("{}（{e}）", self.base))
    }

    /// 回答是不是被网络的登录页顶替了：被重定向到了别的主机，或者状态码是 511（要求先登录网络）。
    /// 重定向到同一台服务器上的别的地址（例如服务器前面的代理配错了）不算，报成服务器的问题。
    fn portal_check(&self, r: &reqwest::Response) -> Option<Error> {
        let st = r.status();
        if st == StatusCode::NETWORK_AUTHENTICATION_REQUIRED {
            return Some(Error::CaptivePortal);
        }
        if !st.is_redirection() {
            return None;
        }
        let loc = r
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let same_server = self.base.join(loc).is_ok_and(|u| {
            u.host_str() == self.base.host_str()
                && u.port_or_known_default() == self.base.port_or_known_default()
        });
        if same_server {
            Some(Error::Server(format!("服务器要求转到 {loc}（{st}）")))
        } else {
            tracing::info!(
                "[服务器] 访问 {} 被转到了 {loc}（{st}），这个网络多半要先登录",
                self.base
            );
            Some(Error::CaptivePortal)
        }
    }

    /// 读成功回答的内容并按 JSON 解析；回来的是网页（网络的登录页）时报 [`Error::CaptivePortal`]。
    async fn decode<T: DeserializeOwned>(&self, r: reqwest::Response) -> Result<T, Error> {
        let ct = r
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = r.bytes().await.map_err(|e| self.unreachable(e))?;
        if looks_like_web_page(ct.as_deref(), &body) {
            tracing::info!(
                "[服务器] 访问 {} 回来的是网页而不是服务器的回答，这个网络多半要先登录",
                self.base
            );
            return Err(Error::CaptivePortal);
        }
        serde_json::from_slice(&body)
            .map_err(|e| Error::Protocol(format!("服务器回复格式不对：{e}")))
    }

    async fn post<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        path: &str,
        req: &Req,
        timeout: Duration,
    ) -> Result<Resp, PostError> {
        let url = self.url(path).map_err(PostError::Other)?;
        let body = serde_json::to_vec(req)
            .map_err(|e| PostError::Other(Error::Protocol(e.to_string())))?;
        let mut rb = self
            .http
            .post(url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(timeout);
        if let Some(key) = &self.key {
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let nonce = vv_proto::session::to_hex(&rand::random::<[u8; 16]>());
            let mac = auth::sign(key, "POST", url.path(), time, &nonce, &body);
            rb = rb
                .header(auth::HDR_TIME, time.to_string())
                .header(auth::HDR_NONCE, nonce)
                .header(auth::HDR_MAC, mac);
        }
        let r = rb
            .body(body)
            .send()
            .await
            .map_err(|e| PostError::Other(self.unreachable(e)))?;
        if let Some(e) = self.portal_check(&r) {
            return Err(PostError::Other(e));
        }
        let status = r.status();
        if status.is_success() {
            self.decode(r).await.map_err(PostError::Other)
        } else {
            let msg = r
                .json::<ErrorResponse>()
                .await
                .map(|e| e.error)
                .unwrap_or_default();
            Err(PostError::Status(status, msg))
        }
    }

    fn common_error(e: PostError) -> Error {
        match e {
            PostError::Other(e) => e,
            PostError::Status(StatusCode::UNAUTHORIZED, _) => Error::AccessDenied,
            PostError::Status(StatusCode::TOO_MANY_REQUESTS, _) => Error::RateLimited,
            PostError::Status(s, m) => Error::Server(format!("{s}：{m}")),
        }
    }

    pub async fn info(&self) -> Result<InfoResponse, Error> {
        let r = self
            .http
            .get(self.url("v1/info")?)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| self.unreachable(e))?;
        if let Some(e) = self.portal_check(&r) {
            return Err(e);
        }
        if !r.status().is_success() {
            return Err(Error::Server(format!("{}", r.status())));
        }
        self.decode(r).await
    }

    pub async fn register(&self, req: &RegisterRequest) -> Result<RegisterResponse, Error> {
        self.post("v1/host/register", req, Duration::from_secs(10))
            .await
            .map_err(Self::common_error)
    }

    /// 长轮询。`Ok(None)` 表示服务器不认识这个设备码（需要重新注册）。
    pub async fn poll(&self, req: &PollRequest) -> Result<Option<PollResponse>, Error> {
        let timeout = Duration::from_secs(req.wait_secs + 10);
        match self.post("v1/host/poll", req, timeout).await {
            Ok(r) => Ok(Some(r)),
            Err(PostError::Status(StatusCode::NOT_FOUND | StatusCode::FORBIDDEN, _)) => Ok(None),
            Err(e) => Err(Self::common_error(e)),
        }
    }

    pub async fn lookup(&self, req: &LookupRequest) -> Result<LookupResponse, Error> {
        match self.post("v1/lookup", req, Duration::from_secs(15)).await {
            Ok(r) => Ok(r),
            Err(PostError::Status(StatusCode::NOT_FOUND, _)) => Err(Error::DeviceNotFound),
            Err(e) => Err(Self::common_error(e)),
        }
    }
}

/// 内容是不是网页（而不是服务器的 JSON 回答）。
fn looks_like_web_page(content_type: Option<&str>, body: &[u8]) -> bool {
    content_type.is_some_and(|c| c.to_ascii_lowercase().contains("text/html"))
        || body.trim_ascii_start().first() == Some(&b'<')
}

// ---------------------------------------------------------------- 候选地址

/// 这组服务器地址看起来是不是“别人的电脑当的服务器”：除本机回环地址外，全是局域网 IPv4 或 IPv6 地址
/// （内置服务器、连接码给的就是这样），没有任何公网 IPv4 或域名（云主机一般是这两种）。
/// 用来在全都连不上时换一种说法（见 [`Error::PeerServerUnreachable`]）。
pub fn looks_peer_hosted(candidates: &[String]) -> bool {
    let mut any = false;
    for c in candidates {
        let Some(canon) = vv_proto::joincode::canonical_server(c) else {
            return false;
        };
        let rest = canon.trim_start_matches("http://");
        let host = if let Some(r) = rest.strip_prefix('[') {
            r.split_once(']').map_or(r, |x| x.0)
        } else {
            rest.rsplit_once(':').map_or(rest, |x| x.0)
        };
        match host.parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() => continue,
            Ok(IpAddr::V6(_)) => {}
            Ok(IpAddr::V4(v4)) => {
                let o = v4.octets();
                let cgnat = o[0] == 100 && (o[1] & 0xC0) == 64;
                if !(v4.is_private() || v4.is_link_local() || cgnat) {
                    return false;
                }
            }
            Err(_) => return false, // 域名
        }
        any = true;
    }
    any
}

/// 同一台服务器的一组候选地址（例如家里 Wi-Fi 里的局域网地址、外面能用的公网地址）。
///
/// `candidates` 非空时就用它（按顺序，去掉空的和重复的）；否则只用 `primary`。地址按原样使用
/// （调用方负责补 `http://` 和端口）。
pub fn server_list(primary: &str, candidates: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let src: Vec<&str> = if candidates.iter().any(|c| !c.trim().is_empty()) {
        candidates.iter().map(String::as_str).collect()
    } else {
        vec![primary]
    };
    for c in src {
        let c = c.trim();
        if !c.is_empty() && !out.iter().any(|x| x == c) {
            out.push(c.to_string());
        }
    }
    out
}

/// 连不上服务器之后，重新选一次地址有没有可能选出不同的结果：有几个候选地址，或者唯一的地址是域名
/// （域名可能已经指向新的 IP，例如家里宽带重拨后的动态域名）。只有一个 IP 地址时没有意义。
pub(crate) fn worth_repicking(servers: &[String]) -> bool {
    match servers {
        [] => false,
        [one] => one.parse::<reqwest::Url>().is_ok_and(|u| {
            u.host_str().is_some_and(|h| {
                h.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<IpAddr>()
                    .is_err()
            })
        }),
        _ => true,
    }
}

/// 选中的服务器地址。
#[derive(Debug, Clone)]
pub struct Picked {
    /// 用这个地址建好的客户端。
    pub client: Client,
    /// 这个地址上 `/v1/info` 的回答。
    pub info: InfoResponse,
    /// 选中的地址（候选列表里的原文）。
    pub url: String,
    /// 它在候选列表里的位置（0 起）。
    pub index: usize,
}

impl Picked {
    /// 与正在用的地址（`url` 和当初解析到的 IP）相比是不是换了：地址不同，或者域名没变但指向了新的 IP。
    pub(crate) fn differs_from(&self, url: &str, ip: IpAddr) -> bool {
        self.url != url || self.client.server_ip() != ip
    }
}

/// 两次 `/v1/info` 里的地址反射端点是不是不同（服务器重启后端点的身份会变，旧的连不上了）。
pub(crate) fn reflect_changed(a: &InfoResponse, b: &InfoResponse) -> bool {
    let key = |i: &InfoResponse| {
        (
            i.reflect_id,
            i.reflect_port,
            i.reflect_alt_id,
            i.reflect_alt_port,
        )
    };
    key(a) != key(b)
}

/// 一个地址试通了：客户端、`/v1/info` 的回答、地址原文。
type Probed = (Client, InfoResponse, String);

/// 选地址的参数。
#[derive(Debug, Clone, Copy)]
pub struct PickOptions {
    /// 每个地址最多等多久（解析域名 + 读 `/v1/info`）。
    pub per_try: Duration,
    /// 后面的地址先通了时，再等排在前面、还没回答的地址多久（排在前面的优先）。
    pub grace: Duration,
}

impl Default for PickOptions {
    fn default() -> Self {
        Self {
            per_try: Duration::from_secs(4),
            grace: Duration::from_millis(300),
        }
    }
}

/// 从候选地址里选一个通的：同时去试，按顺序优先（排在前面的通了就用它；后面的先通时，
/// 再等前面的最多 [`PickOptions::grace`]）。只有一个地址时与以前完全一样（不另加超时）。
/// 全都不通时返回第一个地址的错误（只有一个时）或一句汇总。
pub async fn pick_server(candidates: &[String], access_key: Option<&str>) -> Result<Picked, Error> {
    pick_server_with(candidates, access_key, PickOptions::default()).await
}

/// 同 [`pick_server`]，可以指定参数（测试用）。
///
/// 全都连不上、而且这些地址看起来是别人的电脑当的服务器（[`looks_peer_hosted`]）时，报
/// [`Error::PeerServerUnreachable`]，好给用户换一种说法。
pub async fn pick_server_with(
    candidates: &[String],
    access_key: Option<&str>,
    opts: PickOptions,
) -> Result<Picked, Error> {
    match pick_inner(candidates, access_key, opts).await {
        Err(Error::ServerUnreachable(s)) if looks_peer_hosted(candidates) => {
            Err(Error::PeerServerUnreachable(s))
        }
        r => r,
    }
}

async fn pick_inner(
    candidates: &[String],
    access_key: Option<&str>,
    opts: PickOptions,
) -> Result<Picked, Error> {
    match candidates {
        [] => Err(Error::InvalidConfig("没有填写服务器地址".into())),
        [one] => {
            let client = Client::new(one, access_key).await?;
            let info = client.info().await?;
            Ok(Picked {
                client,
                info,
                url: one.clone(),
                index: 0,
            })
        }
        many => {
            let mut set = tokio::task::JoinSet::new();
            for (i, url) in many.iter().enumerate() {
                let url = url.clone();
                let key = access_key.map(str::to_string);
                let per_try = opts.per_try;
                set.spawn(async move {
                    let r = tokio::time::timeout(per_try, async {
                        let client = Client::new(&url, key.as_deref()).await?;
                        let info = client.info().await?;
                        Ok::<_, Error>((client, info))
                    })
                    .await
                    .unwrap_or_else(|_| {
                        Err(Error::ServerUnreachable(format!(
                            "{url}（{} 秒没有回应）",
                            per_try.as_secs_f32()
                        )))
                    });
                    (i, url, r)
                });
            }
            let mut results: Vec<Option<Result<Probed, Error>>> =
                (0..many.len()).map(|_| None).collect();
            let mut deadline: Option<tokio::time::Instant> = None;
            loop {
                // 已有能用的：排在它前面的都有了结果（都不通），或者等前面的等够了，就用它。
                if let Some(best) = results.iter().position(|r| matches!(r, Some(Ok(_)))) {
                    let earlier_done = results[..best].iter().all(Option::is_some);
                    let waited = deadline.is_some_and(|d| tokio::time::Instant::now() >= d);
                    if earlier_done || waited {
                        set.abort_all();
                        let Some(Some(Ok((client, info, url)))) = results.into_iter().nth(best)
                        else {
                            unreachable!("上面刚看过是 Ok");
                        };
                        tracing::info!("[服务器] 选用第 {} 个地址 {url}", best + 1);
                        return Ok(Picked {
                            client,
                            info,
                            url,
                            index: best,
                        });
                    }
                    deadline.get_or_insert_with(|| tokio::time::Instant::now() + opts.grace);
                }
                let next = match deadline {
                    Some(d) => tokio::select! {
                        r = set.join_next() => r,
                        _ = tokio::time::sleep_until(d) => continue,
                    },
                    None => set.join_next().await,
                };
                match next {
                    Some(Ok((i, url, r))) => {
                        if let Err(e) = &r {
                            tracing::info!("[服务器] 第 {} 个地址 {url} 不通：{e}", i + 1);
                        }
                        results[i] = Some(r.map(|(c, info)| (c, info, url)));
                    }
                    Some(Err(_)) => {} // 任务被取消或 panic：当作没有结果，下面按“全都结束”处理。
                    None => {
                        // 全部结束，没有能用的。
                        if let Some(best) = results.iter().position(|r| matches!(r, Some(Ok(_)))) {
                            // 理论上不会走到这里（上面会先返回），保险起见。
                            let Some(Some(Ok((client, info, url)))) = results.into_iter().nth(best)
                            else {
                                unreachable!();
                            };
                            return Ok(Picked {
                                client,
                                info,
                                url,
                                index: best,
                            });
                        }
                        let errs: Vec<Error> = results
                            .into_iter()
                            .flatten()
                            .filter_map(Result::err)
                            .collect();
                        // 访问密钥不对之类的问题，所有地址都一样，直接报它。
                        if let Some(e) = errs
                            .iter()
                            .find(|e| !matches!(e, Error::ServerUnreachable(_) | Error::Network(_)))
                        {
                            return Err(e.clone());
                        }
                        return Err(Error::ServerUnreachable(format!(
                            "{} 个地址都连不上（{}）",
                            many.len(),
                            many.join("、")
                        )));
                    }
                }
            }
        }
    }
}

/// 地址反射客户端：经由我们自己的 iroh 端点（同一个 UDP 套接字）连到服务器，
/// 让服务器告诉我们 NAT 外面看到的 IP:端口。连接保持打开，顺便维持 NAT 映射。
#[derive(Debug)]
pub struct Reflector {
    server: EndpointAddr,
    server_sock: SocketAddr,
    /// 第二个反射端点（新版服务器才有），用来判断 NAT 映射方式，见 [`crate::netcheck`]。
    alt: Option<EndpointAddr>,
    conn: Option<Connection>,
    current: Option<SocketAddr>,
}

impl Reflector {
    /// 根据 `/v1/info` 的结果创建；服务器没开反射时返回 `None`。
    pub fn new(client: &Client, info: &InfoResponse) -> Option<Self> {
        let (Some(id), Some(port)) = (info.reflect_id, info.reflect_port) else {
            return None;
        };
        let addr = SocketAddr::new(client.server_ip(), port);
        let alt = match (info.reflect_alt_id, info.reflect_alt_port) {
            (Some(id), Some(p)) => Some(EndpointAddr::from_parts(
                id,
                [TransportAddr::Ip(SocketAddr::new(client.server_ip(), p))],
            )),
            _ => None,
        };
        Some(Self {
            server: EndpointAddr::from_parts(id, [TransportAddr::Ip(addr)]),
            server_sock: addr,
            alt,
            conn: None,
            current: None,
        })
    }

    /// 第二个反射端点（服务器支持时）。
    pub fn alt(&self) -> Option<&EndpointAddr> {
        self.alt.as_ref()
    }

    /// 主反射端点的 UDP 地址。
    pub fn server_sock(&self) -> SocketAddr {
        self.server_sock
    }

    /// 最近一次反射到的本机外部地址。
    pub fn current(&self) -> Option<SocketAddr> {
        self.current
    }

    /// 查询一次公网地址；如有变化，更新到端点的对外地址列表里。返回当前地址。
    pub async fn refresh(&mut self, ep: &Endpoint) -> Result<SocketAddr, Error> {
        let observed = tokio::time::timeout(Duration::from_secs(5), self.query(ep))
            .await
            .map_err(|_| Error::Network("地址反射超时".into()))
            .and_then(|r| r);
        let observed = match observed {
            Ok(a) => a,
            Err(e) => {
                self.conn = None;
                return Err(e);
            }
        };
        if self.current != Some(observed) {
            if let Some(old) = self.current.take() {
                ep.remove_external_addr(&old).await;
            }
            ep.add_external_addr(observed).await;
            self.current = Some(observed);
        }
        Ok(observed)
    }

    async fn query(&mut self, ep: &Endpoint) -> Result<SocketAddr, Error> {
        let net = |e: &dyn std::fmt::Display| Error::Network(format!("地址反射失败：{e}"));
        let conn = match &self.conn {
            Some(c) if c.close_reason().is_none() => c.clone(),
            _ => {
                let c = ep
                    .connect(self.server.clone(), vv_proto::ALPN_REFLECT)
                    .await
                    .map_err(|e| net(&format!("{e}（检查服务器的 UDP 端口是否放行）")))?;
                self.conn = Some(c.clone());
                c
            }
        };
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| net(&e))?;
        send.write_all(&[1]).await.map_err(|e| net(&e))?;
        send.finish().map_err(|e| net(&e))?;
        let text = recv.read_to_end(128).await.map_err(|e| net(&e))?;
        let text = String::from_utf8_lossy(&text);
        text.parse()
            .map_err(|_| Error::Protocol(format!("服务器返回的地址格式不对：{text}")))
    }
}

/// 等待端点拿到至少一个本地 IP 地址（刚绑定时可能还是空的）。
pub async fn wait_for_addrs(ep: &Endpoint, max: Duration) -> EndpointAddr {
    let deadline = tokio::time::Instant::now() + max;
    loop {
        let a = ep.addr();
        if a.ip_addrs().next().is_some() || tokio::time::Instant::now() >= deadline {
            return a;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// [`check_server`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCheck {
    /// 服务器版本。
    pub version: String,
    /// 是否开启了 UDP 中转。
    pub relay: bool,
    /// 是否开启了地址反射。
    pub reflect: bool,
}

/// 检查会合服务器能否访问、访问密钥是否正确（“测试连接”按钮用）。
///
/// 先读 `/v1/info`（不需要密钥），再用一个不存在的设备码发一次不等待的长轮询：
/// 密钥不对时服务器在密钥检查这一步就返回 401；密钥对时返回“未注册”，没有任何副作用
/// （长轮询失败不计入查询限流）。服务器没有设置密钥时，填了密钥也一样能通过。
pub async fn check_server(server: &str, access_key: Option<&str>) -> Result<ServerCheck, Error> {
    check_servers(&[server.to_string()], access_key)
        .await
        .map(|(c, _)| c)
}

/// 同 [`check_server`]，但从一组候选地址里选一个通的来检查；另外返回选中的地址和服务器告诉的候选地址
/// （见 [`InfoResponse::addresses`]）。
pub async fn check_servers(
    candidates: &[String],
    access_key: Option<&str>,
) -> Result<(ServerCheck, Picked), Error> {
    let picked = pick_server(candidates, access_key).await?;
    let (client, info) = (&picked.client, &picked.info);
    let probe = PollRequest {
        code: "000000000".into(),
        token: String::new(),
        addr: EndpointAddr::new(iroh::SecretKey::generate().public()),
        base_port: vv_proto::ports::DEFAULT_BASE_PORT,
        wait_secs: 0,
    };
    client.poll(&probe).await?;
    Ok((
        ServerCheck {
            version: info.version.clone(),
            relay: info.relay,
            reflect: info.reflect_id.is_some(),
        },
        picked,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn peer_hosted_lists() {
        // 连接码给的：局域网地址、IPv6（含虚拟网卡那类）。
        assert!(looks_peer_hosted(&v(&[
            "http://192.168.43.20:7843",
            "http://172.24.16.1:7843",
            "http://[2001:db8::20]:7843",
        ])));
        assert!(looks_peer_hosted(&v(&["192.168.1.5"])));
        // 本机自己当服务器：回环之外还有局域网地址。
        assert!(looks_peer_hosted(&v(&[
            "http://127.0.0.1:7843",
            "http://10.0.0.5:7843"
        ])));
        // 只有回环、空列表：不算。
        assert!(!looks_peer_hosted(&v(&["http://127.0.0.1:7843"])));
        assert!(!looks_peer_hosted(&[]));
        // 有公网 IPv4 或域名的：云主机，用原来的说法。
        assert!(!looks_peer_hosted(&v(&["http://203.0.113.5:7843"])));
        assert!(!looks_peer_hosted(&v(&[
            "http://192.168.1.5:7843",
            "http://home.example:7843"
        ])));
        assert!(!looks_peer_hosted(&v(&[
            "http://192.168.1.5:7843",
            "http://203.0.113.5:7843"
        ])));
    }

    #[test]
    fn repicking_a_single_address() {
        assert!(!worth_repicking(&[]));
        assert!(!worth_repicking(&v(&["http://203.0.113.5:7843"])));
        assert!(!worth_repicking(&v(&["http://[2001:db8::1]:7843"])));
        assert!(worth_repicking(&v(&["http://home.example:7843"])));
        assert!(worth_repicking(&v(&[
            "http://203.0.113.5:7843",
            "http://203.0.113.6:7843"
        ])));
    }

    #[test]
    fn web_pages_are_recognized() {
        assert!(looks_like_web_page(Some("text/html; charset=utf-8"), b"{}"));
        assert!(looks_like_web_page(Some("TEXT/HTML"), b""));
        assert!(looks_like_web_page(None, b"  \n<!DOCTYPE html><html>"));
        assert!(looks_like_web_page(Some("application/json"), b"<html>"));
        assert!(!looks_like_web_page(
            Some("application/json"),
            br#"{"version":"1"}"#
        ));
        assert!(!looks_like_web_page(None, b"not json"));
    }
}
