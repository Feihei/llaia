use crate::config::Config;
use crate::security::egress::{ssrf_check, url_host, WebFetchGate};
use crate::tools::search::tavily::TavilyProvider;
use crate::tools::search::tinyfish::TinyFishProvider;
use crate::tools::search::Extractor;
use crate::tools::{Tool, ToolKind};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::StreamExt as FuturesStreamExt;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// 下载字节硬上限：避免把整站大文件/视频灌进内存。抽取后还会按 `max_chars` 二次截断文本。
const MAX_DOWNLOAD_BYTES: usize = 4 * 1024 * 1024;

/// 解析 `web_fetch.extract_provider` 引用为服务端抽取器（P8 / T2 泛化）。
/// 须为提供 extract 能力的 service family provider（见 `EXTRACT_PLATFORMS`）。
/// 返回 `Ok(None)` = 引用为空（本地抽取）；`Err` = 引用无效（调用方 warn 后退化本地）。
pub fn resolve_extractor(config: &Config, id: &str) -> Result<Option<Arc<dyn Extractor>>> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    let Some(prov) = config.provider.get(id) else {
        anyhow::bail!("provider '{id}' not configured");
    };
    if !prov.is_service() {
        anyhow::bail!("provider '{id}' is not a service-family provider");
    }
    if prov.api_key.is_empty() {
        anyhow::bail!("provider '{id}' has an empty api_key");
    }
    // 按 platform 分派实现（不再硬编码单一类型）：新增抽取商在这里加一支即可。
    let extractor: Arc<dyn Extractor> = match prov.search_platform() {
        Some("tavily") => Arc::new(TavilyProvider::new(prov.api_key.clone())?),
        Some("tinyfish") => Arc::new(TinyFishProvider::new(prov.api_key.clone())?),
        other => anyhow::bail!(
            "provider '{id}' (platform {other:?}) has no extract capability (supported: {})",
            crate::config::EXTRACT_PLATFORMS.join("|")
        ),
    };
    Ok(Some(extractor))
}

pub struct WebFetch {
    client: reqwest::Client,
    max_chars: usize,
    /// 可选服务端抽取器（由 `web_fetch.extract_provider` 引用解析）。
    /// `None` 时走本地 readability / html2text 抽取。
    extractor: Option<Arc<dyn Extractor>>,
    /// 出站域名闸门（允许清单 + 首访批准集）
    gate: Arc<WebFetchGate>,
    /// 作用域持久授权（Host 授权与 gate 批准集同为放行来源）
    grants: Option<Arc<crate::security::GrantStore>>,
}

impl WebFetch {
    pub fn new(
        max_chars: usize,
        extractor: Option<Arc<dyn Extractor>>,
        gate: Arc<WebFetchGate>,
    ) -> Result<Self> {
        let client = crate::http::client_builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent("LLAIA-web_fetch/0.1")
            .build()?;
        Ok(Self {
            client,
            max_chars,
            extractor,
            gate,
            grants: None,
        })
    }

    /// 注入作用域持久授权存储（与 GuardCtx 共享同一 Arc）。
    pub fn with_grants(mut self, grants: Option<Arc<crate::security::GrantStore>>) -> Self {
        self.grants = grants;
        self
    }

    fn truncate(&self, text: &str) -> String {
        if text.chars().count() > self.max_chars {
            let mut truncated: String = text.chars().take(self.max_chars).collect();
            truncated.push_str("\n\n... [content truncated to max_chars] ...");
            truncated
        } else {
            text.to_string()
        }
    }
}

#[async_trait]
impl Tool for WebFetch {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn description(&self) -> &str {
        "Fetch a web page and return its main content as clean plain text. \
         HTML is converted to readable text (via the configured server-side \
         extractor when one is set, otherwise local extraction). JSON / plain text / \
         markdown are returned as-is. Only GET; follows redirects."
    }
    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "HTTP(S) URL" }
            },
            "required": ["url"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Egress
    }
    async fn execute(&self, args: &Value, channel: &str) -> Result<String> {
        let url = args
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'url'"))?;

        // L4 出站闸门：SSRF 无条件常开；域名闸门按频道分档（交互 = allowed ∪
        // approved，非交互 = allowed only，未配置 fail-closed）。执行层复查是
        // 双保险——审批层已挡 delegate/yolo 早退之前的判定。
        ssrf_check(url).await?;
        self.egress_check(url, channel)?;

        self.fetch(url).await
    }

    /// 批准豁免入口（`/ok` 后）：SSRF 仍无条件常开（不涉可用性取舍）；
    /// 域名闸门豁免——用户已见完整 URL 并批准。授权记忆由 `/ok` 解析层按
    /// once/session/always 作用域登记到 GrantStore（本入口不自行持久化）。
    async fn execute_approved(
        &self,
        args: &Value,
        _channel: &str,
        _event_tx: Option<&tokio::sync::mpsc::Sender<crate::agent::TurnEvent>>,
    ) -> Result<String> {
        let url = args
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'url'"))?;
        ssrf_check(url).await?;
        self.fetch(url).await
    }
}

impl WebFetch {
    async fn fetch(&self, url: &str) -> Result<String> {
        // 优先走服务端抽取（对反爬 / JS 渲染页成功率更高，对应 AstrBot 做法）。
        // 失败则退化为本地解析，保证可用性。
        if let Some(extractor) = &self.extractor {
            match extractor.extract(url).await {
                Ok(text) => return Ok(self.truncate(&text)),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        extractor = extractor.extractor_name(),
                        "server-side extract failed, falling back to local parse"
                    )
                }
            }
        }

        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| anyhow!("fetch {}: {}", url, e))?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {} for {}", resp.status(), url));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        // 非 HTML 类型原样透传（zeroclaw 做法），仅做体积截断。
        let is_html = content_type.contains("text/html") || content_type.is_empty();
        if !is_html {
            if content_type.contains("text/plain")
                || content_type.contains("text/markdown")
                || content_type.contains("application/json")
            {
                let bytes = read_limited(resp).await?;
                let text = String::from_utf8_lossy(&bytes);
                return Ok(self.truncate(&text));
            }
            return Err(anyhow!(
                "unsupported content type: {}. web_fetch supports text/html, text/plain, text/markdown, application/json",
                content_type
            ));
        }

        // HTML：本地抽取。先 readability 取主内容，抽不出（过短 / 非文章页）再退 html2text 全页。
        let bytes = read_limited(resp).await?;
        let text = local_extract_html(&bytes, url);
        Ok(self.truncate(&text))
    }

    /// 域名闸门复查（execute 路径；与审批层同一套规则）。
    fn egress_check(&self, url: &str, channel: &str) -> Result<()> {
        let Some(host) = url_host(url) else {
            return Ok(()); // 无 host 的畸形 URL 交给 fetch 自然报错
        };
        let ok = if let Some(grants) = &self.grants {
            if grants.permits_host(&host) {
                true
            } else if crate::security::is_interactive_channel(channel) {
                self.gate.permits(&host)
            } else {
                self.gate.allowed_contains(&host)
            }
        } else if crate::security::is_interactive_channel(channel) {
            self.gate.permits(&host)
        } else {
            self.gate.allowed_contains(&host)
        };
        if ok {
            return Ok(());
        }
        anyhow::bail!(
            "[egress-guard] domain `{host}` is not allowed for web_fetch on channel `{channel}`. {}",
            crate::path_guard::HARD_BOUNDARY_NOTICE
        )
    }
}

/// 流式读取响应体，受 `MAX_DOWNLOAD_BYTES` 上限保护，避免把大文件整块载入内存。
async fn read_limited(resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = FuturesStreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|e| anyhow!("read body: {}", e))?;
        if bytes.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
            let remaining = MAX_DOWNLOAD_BYTES - bytes.len();
            bytes.extend_from_slice(&chunk[..remaining]);
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// 本地 HTML → 纯文本：readability 取主内容为主，html2text 全页为兜底。
fn local_extract_html(bytes: &[u8], url: &str) -> String {
    // readability 需要 url::Url；解析失败不影响，退 html2text。
    if let Ok(parsed_url) = url::Url::parse(url) {
        let mut slice: &[u8] = bytes;
        if let Ok(product) = readability::extractor::extract(&mut slice, &parsed_url) {
            let t = product.text.trim().to_string();
            // readability 对导航页/列表页可能只抽到很少内容，交给 html2text 全页兜底。
            if t.chars().count() > 200 {
                return t;
            }
        }
    }
    // 兜底：html2text 全页转换（width=100 仅影响换行，不影响内容）。
    match html2text::from_read(bytes, 100) {
        Ok(t) => t,
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------------- 本地抽取 / 截断 ----------------

    #[test]
    fn local_extract_strips_html_to_text() {
        let html = b"<html><head><title>Headline</title></head><body>\
            <nav>menu</nav>\
            <article><p>The quick brown fox jumps over the lazy dog near the river bank this morning.</p></article>\
            </body></html>";
        let text = local_extract_html(html, "https://example.com/news/1");
        assert!(
            text.contains("quick brown fox"),
            "expected readable text, got: {text}"
        );
        assert!(
            !text.contains("<article>"),
            "raw tags must be stripped, got: {text}"
        );
    }

    #[test]
    fn truncate_appends_marker_when_over_limit() {
        let wf = WebFetch::new(10, None, Arc::new(WebFetchGate::new(Vec::new()))).unwrap();
        let out = wf.truncate("abcdefghijklmnopqrstuvwxyz");
        assert!(out.chars().count() > 10, "keeps max_chars plus marker");
        assert!(out.contains("truncated"), "missing truncation marker");
    }

    #[test]
    fn truncate_keeps_short_text() {
        let wf = WebFetch::new(10, None, Arc::new(WebFetchGate::new(Vec::new()))).unwrap();
        assert_eq!(wf.truncate("short"), "short");
    }

    #[test]
    fn constructs_without_extractor() {
        // 未配置服务端抽取器时仍应构造成功（纯本地抽取路径）。
        let wf = WebFetch::new(20_000, None, Arc::new(WebFetchGate::new(Vec::new()))).unwrap();
        assert_eq!(wf.name(), "web_fetch");
    }

    /// 直接走 serde（跳过 `Config::load` 的迁移与校验）——本组测试只关心
    /// `resolve_extractor` 的分派，平台合法性由 config.rs 的 load 期测试覆盖。
    fn cfg_with_provider(platform: &str, api_key: &str) -> Config {
        let toml = format!(
            r#"
[provider.tf]
type = "search"
platform = "{platform}"
api_key = "{api_key}"
"#
        );
        toml::from_str::<Config>(&toml).unwrap()
    }

    #[test]
    fn resolve_extractor_dispatches_by_platform() {
        let tavily = resolve_extractor(&cfg_with_provider("tavily", "k"), "tf")
            .unwrap()
            .unwrap();
        assert_eq!(tavily.extractor_name(), "tavily");

        // T2 的核心断言：tinyfish 不再被 "v1: tavily only" 挡在 extract 通路外。
        let tinyfish = resolve_extractor(&cfg_with_provider("tinyfish", "k"), "tf")
            .unwrap()
            .unwrap();
        assert_eq!(tinyfish.extractor_name(), "tinyfish");
    }

    #[test]
    fn resolve_extractor_empty_reference_means_local_parse() {
        assert!(resolve_extractor(&cfg_with_provider("tinyfish", "k"), "  ")
            .unwrap()
            .is_none());
    }

    #[test]
    fn resolve_extractor_rejects_platform_without_extract() {
        // `Arc<dyn Extractor>` 不实现 Debug，故用 `.err()` 避开 unwrap_err 的 Debug 界。
        let err = resolve_extractor(&cfg_with_provider("brave", "k"), "tf")
            .err()
            .expect("brave is search-only")
            .to_string();
        assert!(err.contains("no extract capability"), "{err}");
        assert!(err.contains("tavily|tinyfish"), "{err}");
    }

    #[test]
    fn resolve_extractor_rejects_empty_api_key() {
        let err = resolve_extractor(&cfg_with_provider("tinyfish", ""), "tf")
            .err()
            .expect("empty api_key must be rejected")
            .to_string();
        assert!(err.contains("empty api_key"), "{err}");
    }
}
