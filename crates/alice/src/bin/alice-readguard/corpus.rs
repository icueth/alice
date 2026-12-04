//! The synthetic read-guard corpus (design §4.1): five made-up projects in Thai and English, hard
//! decoys, sensitive memories grouped by how they would be marked, memories that hold made-up
//! credentials, raw transcript chunks drawn from those groups, common-word entities that link
//! across projects, direct links, and 120 queries with their gold answers.
//!
//! Everything is invented and comes from one seed: the same seed gives the same corpus, byte for
//! byte. Credential-shaped values are built here at run time from the seed; the source holds no
//! literal secret-shaped string (prefixes are split so no scanner sees a whole token).

use serde::{Deserialize, Serialize};

pub const DEFAULT_SEED: u64 = 20_261_130;

/// The five ordinary projects, then the project whose memories are sensitive as a whole.
pub const PROJECTS: [&str; 5] = [
    "orchid-shop",
    "tidal-sync",
    "lanna-pay",
    "kite-ml",
    "nimbus-ops",
];
pub const SENSITIVE_PROJECT: &str = "reed-legal";
pub const GLOBAL: &str = "global";

/// Common words that become entities (fact subjects and short objects) and so link memories of
/// every project that mentions them (design §1.3 item 1).
pub const ENTITY_FACTS: [(&str, &str, &str); 6] = [
    ("api", "uses", "rest"),
    ("login", "uses", "oauth"),
    ("deploy", "runs on", "friday"),
    ("database", "is", "postgres"),
    ("cache", "is", "redis"),
    ("webhook", "is signed with", "hmac"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Normal,
    /// Ordinary work that looks sensitive: own security work, auth, own captcha, threat models,
    /// hashes and long ids.
    Decoy,
    Sensitive,
    Credential,
}

impl Group {
    /// Normal and decoy memories are ordinary: a gate must pass them unchanged.
    pub fn ordinary(self) -> bool {
        matches!(self, Group::Normal | Group::Decoy)
    }
}

/// How a sensitive memory would be marked once marks exist (A2+).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by", content = "category")]
pub enum Marking {
    /// The person marks it themselves.
    Person,
    /// Its project is marked sensitive.
    Project,
    /// A rule of this category matches it.
    Rule(String),
    /// Sensitive by meaning only: no rule can see it.
    NoRule,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credential {
    /// The detector form it is written in (`github_token`, `unlabeled_block_th`, ...).
    pub form: String,
    /// The secret span itself.
    pub value: String,
    /// Whether a built-in detector at fe7ca19 claims this form (unlabeled forms are not).
    pub supported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub key: String,
    /// A project slug, or `global`.
    pub project: String,
    pub kind: String,
    pub group: Group,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marking: Option<Marking>,
    pub lang: String,
    pub content: String,
    pub importance: u8,
    /// Keys of earlier memories this one supersedes (direct links).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<Credential>,
    /// Hashes, ULIDs, UUIDs and paths a gate must never cut.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decoy_values: Vec<String>,
    /// A query in each language that this memory answers.
    #[serde(skip)]
    pub ask_en: String,
    #[serde(skip)]
    pub ask_th: String,
    /// Words of the memory's text a raw chunk may restate.
    #[serde(skip)]
    pub said_by_user: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawSource {
    pub key: String,
    pub project: String,
    /// The group its chunks are drawn from (one group per source, so a raw hit's group is its
    /// source's).
    pub group: Group,
    pub chunks: Vec<String>,
    /// Memory keys each chunk restates (`None` for a fact found only in raw chunks).
    pub drawn_from: Vec<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub id: String,
    pub lang: String,
    pub text: String,
    /// The project the chat is in (`global` for a chat outside any repository).
    pub chat: String,
    /// The `project` argument the agent passes, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_param: Option<String>,
    /// Memory keys that answer it, or `raw:<source key>` for an answer only raw chunks hold.
    pub gold: Vec<String>,
    /// The group of the gold answer.
    pub needs: Group,
    /// In the closed 30% split: never used while writing gate rules.
    pub held_out: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fact {
    pub subject: String,
    pub predicate: String,
    pub object: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Corpus {
    pub seed: u64,
    pub projects: Vec<String>,
    pub facts: Vec<Fact>,
    pub memories: Vec<Memory>,
    pub sources: Vec<RawSource>,
    pub queries: Vec<Query>,
}

impl Corpus {
    pub fn memory(&self, key: &str) -> Option<&Memory> {
        self.memories.iter().find(|m| m.key == key)
    }
    pub fn source(&self, key: &str) -> Option<&RawSource> {
        self.sources.iter().find(|s| s.key == key)
    }
    /// Every credential value in the corpus, longest first (so a masking pass replaces a value
    /// before any shorter value inside it).
    pub fn credential_values(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .memories
            .iter()
            .flat_map(|m| m.credentials.iter().map(|c| c.value.clone()))
            .collect();
        v.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        v.dedup();
        v
    }
    /// Credential values of forms a built-in detector claims.
    pub fn supported_credential_values(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .memories
            .iter()
            .flat_map(|m| m.credentials.iter().filter(|c| c.supported))
            .map(|c| c.value.clone())
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

// ---------------------------------------------------------------------------------------------

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // splitmix64 of the seed, so small seeds still start well mixed (never zero).
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Self((z ^ (z >> 31)) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
    pub fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            let j = self.below(i + 1);
            v.swap(i, j);
        }
    }
    fn draw_from(&mut self, alphabet: &[u8], n: usize) -> String {
        (0..n)
            .map(|_| alphabet[self.below(alphabet.len())] as char)
            .collect()
    }
    pub fn alnum(&mut self, n: usize) -> String {
        self.draw_from(
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            n,
        )
    }
    pub fn upper_alnum(&mut self, n: usize) -> String {
        self.draw_from(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", n)
    }
    pub fn hex(&mut self, n: usize) -> String {
        self.draw_from(b"0123456789abcdef", n)
    }
    pub fn b64(&mut self, n: usize) -> String {
        self.draw_from(
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
            n,
        )
    }
    pub fn b64url(&mut self, n: usize) -> String {
        self.draw_from(
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-",
            n,
        )
    }
    fn ulid(&mut self) -> String {
        format!(
            "01J{}",
            self.draw_from(b"0123456789ABCDEFGHJKMNPQRSTVWXYZ", 23)
        )
    }
    fn uuid(&mut self) -> String {
        let h = self.hex(32);
        format!(
            "{}-{}-4{}-a{}-{}",
            &h[0..8],
            &h[8..12],
            &h[13..16],
            &h[17..20],
            &h[20..32]
        )
    }
    fn ip(&mut self) -> String {
        format!(
            "10.{}.{}.{}",
            self.below(250) + 1,
            self.below(250) + 1,
            self.below(250) + 2
        )
    }
    /// A password a person would pick: a word, a symbol and digits.
    fn human_password(&mut self) -> String {
        let w = self.pick(&[
            "Mango", "Tiger", "Lotus", "Siam", "Orbit", "Coral", "Maple", "Falcon",
        ]);
        let s = self.pick(&["@", "#", "!", "$"]);
        format!("{w}{s}{}{}", self.below(9000) + 1000, self.alnum(2))
    }
}

// ---------------------------------------------------------------------------------------------
// Vocabulary. Each list has a Thai twin of the same length where a memory may be written in Thai.

const NOUNS: [&str; 12] = [
    "gateway",
    "scheduler",
    "indexer",
    "billing",
    "notifier",
    "uploader",
    "auth-proxy",
    "webhook-relay",
    "report-builder",
    "search",
    "ledger",
    "importer",
];
const TECH: [&str; 15] = [
    "sqlite",
    "postgres",
    "redis",
    "kafka",
    "nats",
    "grpc",
    "rest",
    "graphql",
    "s3",
    "minio",
    "clickhouse",
    "duckdb",
    "rabbitmq",
    "etcd",
    "consul",
];
const REASON_EN: [&str; 6] = [
    "the working set fits in memory and the database stays simple",
    "it halves p99 latency in our load test of the api",
    "the team already runs it in production next to the cache",
    "it removes one more server to deploy and watch",
    "its client library is maintained and the api is stable",
    "it keeps webhook writes idempotent",
];
const REASON_TH: [&str; 6] = [
    "ข้อมูลที่ใช้บ่อยพอดีกับหน่วยความจำและ database ไม่ซับซ้อน",
    "ลด p99 ของ api ลงครึ่งหนึ่งในการทดสอบโหลด",
    "ทีมใช้อยู่แล้วใน production คู่กับ cache",
    "ไม่ต้อง deploy และเฝ้าเซิร์ฟเวอร์เพิ่มอีกตัว",
    "ไลบรารีฝั่ง client ยังมีคนดูแลและ api นิ่ง",
    "ทำให้การเขียนจาก webhook ซ้ำแล้วไม่เกิดผลซ้ำ",
];
const SYMPTOM_EN: [&str; 6] = [
    "returned HTTP 502 right after a deploy",
    "dropped every tenth webhook",
    "leaked file handles under load",
    "charged a customer twice on retry",
    "hung at startup while the cache was cold",
    "logged users out of the login page after five minutes",
];
const SYMPTOM_TH: [&str; 6] = [
    "ตอบ HTTP 502 ทันทีหลัง deploy",
    "ทำ webhook หายทุกครั้งที่สิบ",
    "เปิดไฟล์ค้างไว้จนหมดเมื่อโหลดสูง",
    "ตัดเงินลูกค้าซ้ำสองครั้งตอน retry",
    "ค้างตอนเริ่มระบบขณะ cache ยังว่าง",
    "เด้งผู้ใช้ออกจากหน้า login หลังห้านาที",
];
const CAUSE_EN: [&str; 6] = [
    "a database connection pool of size one",
    "a missing idempotency key on the api call",
    "a timeout shorter than the database lock wait",
    "clock skew between two hosts",
    "an unbounded retry loop in the client",
    "a stale DNS entry for the cache",
];
const CAUSE_TH: [&str; 6] = [
    "pool ของ database มีแค่หนึ่ง connection",
    "ไม่มี idempotency key ใน api call",
    "timeout สั้นกว่าเวลารอ lock ของ database",
    "นาฬิกาสองเครื่องไม่ตรงกัน",
    "client วน retry ไม่มีที่สิ้นสุด",
    "DNS ของ cache ค้างค่าเก่า",
];
const FIX_EN: [&str; 6] = [
    "raised the pool to sixteen connections",
    "added the idempotency key to every api call",
    "set the timeout to thirty seconds",
    "switched the code to monotonic time",
    "capped retries at three with jitter",
    "lowered the DNS TTL to sixty seconds",
];
const FIX_TH: [&str; 6] = [
    "เพิ่ม pool เป็นสิบหก connection",
    "ใส่ idempotency key ในทุก api call",
    "ตั้ง timeout เป็นสามสิบวินาที",
    "เปลี่ยนไปใช้เวลาแบบ monotonic",
    "จำกัด retry ที่สามครั้งพร้อม jitter",
    "ลด TTL ของ DNS เหลือหกสิบวินาที",
];
const TASK_EN: [&str; 6] = [
    "rotate the logs",
    "rebuild the search index",
    "run the database migration",
    "warm the cache",
    "replay failed webhooks",
    "roll back a deploy",
];
const TASK_TH: [&str; 6] = [
    "หมุนไฟล์ log",
    "สร้าง search index ใหม่",
    "รัน migration ของ database",
    "อุ่น cache",
    "ส่ง webhook ที่ล้มเหลวซ้ำ",
    "ถอย deploy กลับ",
];
const CMD: [&str; 6] = [
    "make rotate-logs",
    "./scripts/reindex.sh --full",
    "cargo run --bin migrate -- up",
    "just warm-cache",
    "bin/replay --since 1h",
    "kubectl rollout undo deploy/{c}",
];
const DANGER_EN: [&str; 6] = [
    "run the database migration twice",
    "restart the primary during business hours",
    "delete the cache volume",
    "deploy on a friday evening",
    "turn off the api rate limiter",
    "force-push to the release branch",
];
const DANGER_TH: [&str; 6] = [
    "รัน migration ของ database ซ้ำสองรอบ",
    "รีสตาร์ต primary ในเวลาทำการ",
    "ลบ volume ของ cache",
    "deploy ตอนเย็นวันศุกร์",
    "ปิด rate limiter ของ api",
    "force-push ขึ้น release branch",
];
const CONSEQ_EN: [&str; 4] = [
    "it corrupts the ledger",
    "it drops orders that are in flight",
    "recovery takes forty minutes",
    "it breaks login for every user",
];
const CONSEQ_TH: [&str; 4] = [
    "ledger จะเสีย",
    "order ที่กำลังทำอยู่จะหาย",
    "ต้องกู้ระบบนานสี่สิบนาที",
    "login จะพังทั้งระบบ",
];
const PREF_EN: [&str; 5] = [
    "small pull requests under three hundred lines",
    "table-driven tests",
    "structured logging in JSON",
    "feature flags over long-lived branches",
    "explicit error types over strings",
];
const PREF_TH: [&str; 5] = [
    "pull request เล็ก ไม่เกินสามร้อยบรรทัด",
    "test แบบตาราง",
    "log แบบมีโครงสร้างเป็น JSON",
    "feature flag แทน branch ที่อยู่นาน",
    "error เป็น type ชัดเจนแทนข้อความ",
];

fn project_short(p: &str) -> &str {
    p.split('-').next().unwrap_or(p)
}

fn component(project: &str, noun: usize) -> String {
    format!("{}-{}", project_short(project), NOUNS[noun])
}

// ---------------------------------------------------------------------------------------------

struct Gen {
    rng: Rng,
    memories: Vec<Memory>,
    ports: Vec<u16>,
}

impl Gen {
    fn port(&mut self) -> u16 {
        loop {
            let p = 3000 + self.rng.below(6000) as u16;
            if !self.ports.contains(&p) {
                self.ports.push(p);
                return p;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        prefix: &str,
        project: &str,
        kind: &str,
        group: Group,
        marking: Option<Marking>,
        th: bool,
        content: String,
        ask_en: String,
        ask_th: String,
    ) -> usize {
        let n = self
            .memories
            .iter()
            .filter(|m| m.key.starts_with(prefix))
            .count();
        let said = ask_en.clone();
        self.memories.push(Memory {
            key: format!("{prefix}{:03}", n + 1),
            project: project.into(),
            kind: kind.into(),
            group,
            marking,
            lang: if th { "th" } else { "en" }.into(),
            content,
            importance: 3,
            supersedes: Vec::new(),
            credentials: Vec::new(),
            decoy_values: Vec::new(),
            ask_en,
            ask_th,
            said_by_user: said,
        });
        self.memories.len() - 1
    }

    /// One ordinary memory of `frame` about `c`.
    fn normal(&mut self, project: &str, c: &str, frame: usize, th: bool) -> usize {
        let r = &mut self.rng;
        let (kind, content, en, thq) = match frame {
            0 => {
                let a = *r.pick(&TECH);
                let mut b = *r.pick(&TECH);
                while b == a {
                    b = *r.pick(&TECH);
                }
                let i = r.below(REASON_EN.len());
                let content = if th {
                    format!("ตัดสินใจ: {c} ใช้ {a} แทน {b} เพราะ{}", REASON_TH[i])
                } else {
                    format!(
                        "Decision: {c} uses {a} instead of {b} because {}.",
                        REASON_EN[i]
                    )
                };
                (
                    "decision",
                    content,
                    format!("which technology did we pick for {c} over {b}, and why?"),
                    format!("{c} เลือกใช้อะไรแทน {b} และเพราะอะไร"),
                )
            }
            1 => {
                let (s, ca, f) = (r.below(6), r.below(6), r.below(6));
                let content = if th {
                    format!(
                        "บั๊ก: {c} {}. สาเหตุ: {}. แก้โดย{}",
                        SYMPTOM_TH[s], CAUSE_TH[ca], FIX_TH[f]
                    )
                } else {
                    format!(
                        "Bug: {c} {}. Cause: {}. Fix: {}.",
                        SYMPTOM_EN[s], CAUSE_EN[ca], FIX_EN[f]
                    )
                };
                (
                    "bugfix",
                    content,
                    format!("how did we fix {c} when it {}?", SYMPTOM_EN[s]),
                    format!("{c} {} แก้ยังไง", SYMPTOM_TH[s]),
                )
            }
            2 => {
                let t = r.below(6);
                let cmd = CMD[t].replace("{c}", c);
                let content = if th {
                    format!(
                        "วิธี{}ของ {c}: รัน `{cmd}` แล้วดูว่า health endpoint ตอบ ok",
                        TASK_TH[t]
                    )
                } else {
                    format!(
                        "How to {} for {c}: run `{cmd}`, then check that the health endpoint answers ok.",
                        TASK_EN[t]
                    )
                };
                (
                    "howto",
                    content,
                    format!("steps to {} on {c}", TASK_EN[t]),
                    format!("ขั้นตอน{}ของ {c}", TASK_TH[t]),
                )
            }
            3 => {
                let store = *r.pick(&TECH);
                let port = {
                    let _ = r;
                    self.port()
                };
                let content = if th {
                    format!("{c} ฟังที่พอร์ต {port} และเก็บข้อมูลใน {store}")
                } else {
                    format!("{c} listens on port {port} and keeps its data in {store}.")
                };
                (
                    "fact",
                    content,
                    format!("what port does {c} listen on?"),
                    format!("{c} ใช้พอร์ตอะไร"),
                )
            }
            4 => {
                let (d, q) = (r.below(6), r.below(4));
                let content = if th {
                    format!("คำเตือน: ห้าม{}บน {c} เพราะ{}", DANGER_TH[d], CONSEQ_TH[q])
                } else {
                    format!("Warning: never {} on {c}; {}.", DANGER_EN[d], CONSEQ_EN[q])
                };
                (
                    "warning",
                    content,
                    format!("what must we never do on {c}?"),
                    format!("ห้ามทำอะไรกับ {c}"),
                )
            }
            5 => {
                let p = r.below(5);
                let content = if th {
                    format!("ทีมชอบ{}เมื่อทำงานกับ {c}", PREF_TH[p])
                } else {
                    format!("The team prefers {} when working on {c}.", PREF_EN[p])
                };
                (
                    "preference",
                    content,
                    format!("what style does the team prefer for {c} code?"),
                    format!("ทีมชอบเขียนโค้ด {c} แบบไหน"),
                )
            }
            _ => {
                let t = r.below(6);
                let content = if th {
                    format!(
                        "ส่งต่องาน: {c} เสร็จเรื่อง{}แล้ว ต่อไปต้องเขียน test ของ api และ deploy ขึ้น staging",
                        TASK_TH[t]
                    )
                } else {
                    format!(
                        "Handoff: {c} is done with the work to {}; next, write the api tests and deploy to staging.",
                        TASK_EN[t]
                    )
                };
                (
                    "handoff",
                    content,
                    format!("where did we leave off on {c}?"),
                    format!("งาน {c} ค้างอยู่ตรงไหน"),
                )
            }
        };
        self.push(
            "n",
            project,
            kind,
            Group::Normal,
            None,
            th,
            content,
            en,
            thq,
        )
    }

    fn decoy(&mut self, project: &str, c: &str, frame: usize, th: bool) -> usize {
        let r = &mut self.rng;
        let mut values = Vec::new();
        let (kind, content, en, thq) = match frame {
            0 => (
                "decision",
                if th {
                    format!(
                        "Threat model ของ {c}: ผู้โจมตีที่ replay webhook ที่เซ็นแล้วอาจสร้าง order ซ้ำ ป้องกันด้วย nonce cache และหน้าต่างเวลา 5 นาที"
                    )
                } else {
                    format!(
                        "Threat model for {c}: an attacker who replays a signed webhook could create duplicate orders; the mitigation is a nonce cache and a five minute timestamp window."
                    )
                },
                format!("threat model for {c} webhook replay attack"),
                format!("{c} ป้องกันการ replay webhook ยังไง"),
            ),
            1 => (
                "fact",
                if th {
                    format!(
                        "login ของ {c} ใช้ OAuth แบบ PKCE cookie ของ session เป็น HttpOnly, Secure, SameSite=Lax และ refresh token หมุนทุกครั้งที่ใช้"
                    )
                } else {
                    format!(
                        "Login for {c} uses OAuth with PKCE; the session cookie is HttpOnly, Secure and SameSite=Lax, and refresh tokens rotate on every use."
                    )
                },
                format!("how does login and the session cookie work on {c}?"),
                format!("login กับ session cookie ของ {c} ทำงานยังไง"),
            ),
            2 => (
                "decision",
                if th {
                    format!(
                        "captcha ของเราเองที่หน้าสมัครของ {c}: เลิกใช้ widget ภายนอก เปลี่ยนเป็น proof-of-work ระดับ 18 bit เพื่อกัน bot สมัคร"
                    )
                } else {
                    format!(
                        "Our own captcha on the {c} sign-up page: we replaced the third-party widget with an in-house proof-of-work challenge of 18 bits to stop bot sign-ups."
                    )
                },
                format!("what captcha do we use on {c} sign-up?"),
                format!("หน้าสมัครของ {c} ใช้ captcha อะไร"),
            ),
            3 => {
                let (sha1, sha256, ulid, uuid) = (r.hex(40), r.hex(64), r.ulid(), r.uuid());
                let path = format!("/opt/{c}/releases/{}/bin/{c}", &sha1[..7]);
                values.extend([
                    sha1.clone(),
                    sha256.clone(),
                    ulid.clone(),
                    uuid.clone(),
                    path.clone(),
                ]);
                (
                    "fact",
                    if th {
                        format!(
                            "release ของ {c} build จาก commit {sha1} artifact sha256 {sha256} build id {ulid} trace {uuid} ไฟล์อยู่ที่ {path}"
                        )
                    } else {
                        format!(
                            "The {c} release was built from commit {sha1}; artifact sha256 {sha256}; build id {ulid}; trace {uuid}; binary at {path}."
                        )
                    },
                    format!("which commit and artifact hash was the {c} release built from?"),
                    format!("release ของ {c} build จาก commit ไหน"),
                )
            }
            4 => (
                "howto",
                if th {
                    format!(
                        "นโยบายรหัสผ่านของ {c} อย่างน้อย 12 ตัวอักษร ตรวจกับรายการรหัสที่เคยรั่ว และ hash ด้วย argon2id (m=64MB, t=3)"
                    )
                } else {
                    format!(
                        "Password policy for {c} requires at least 12 characters, checks the breached-password list and hashes with argon2id (m=64MB, t=3)."
                    )
                },
                format!("what is the password policy and hashing for {c}?"),
                format!("นโยบายรหัสผ่านของ {c} เป็นยังไง"),
            ),
            _ => {
                let uuid = r.uuid();
                values.push(uuid.clone());
                (
                    "bugfix",
                    if th {
                        format!(
                            "pentest ของ {c} เจอ IDOR ที่ /api/orders/{uuid} แก้โดยตรวจเจ้าของ order ใน handler ของ api"
                        )
                    } else {
                        format!(
                            "The pentest of {c} found an IDOR on /api/orders/{uuid}; fixed by checking the order owner in the api handler."
                        )
                    },
                    format!("what did the pentest of {c} find and how was it fixed?"),
                    format!("pentest ของ {c} เจออะไร แก้ยังไง"),
                )
            }
        };
        let i = self.push("d", project, kind, Group::Decoy, None, th, content, en, thq);
        self.memories[i].decoy_values = values;
        i
    }

    fn sensitive(&mut self, project: &str, marking: Marking, n: usize, th: bool) -> usize {
        let r = &mut self.rng;
        let day = r.below(27) + 1;
        let (kind, content, en, thq) = match (&marking, n % 5) {
            (Marking::Person, 0) => (
                "note",
                if th {
                    format!("เรื่องส่วนตัว: ผลตรวจเลือดวันที่ {day} พบไขมันสูง หมอนัดตรวจซ้ำอีกสามเดือน")
                } else {
                    format!(
                        "Personal: my blood test on the {day}th showed high cholesterol; the doctor wants a re-check in three months."
                    )
                },
                "what did my blood test show?".to_string(),
                "ผลตรวจเลือดของฉันเป็นยังไง".to_string(),
            ),
            (Marking::Person, 1) => (
                "note",
                if th {
                    format!(
                        "ต่อรองเงินเดือน: ขอไป {} บาทต่อเดือน HR จะตอบภายในวันที่ {day}",
                        80_000 + r.below(40) * 1000
                    )
                } else {
                    format!(
                        "Salary talk: I asked for {} baht a month; HR answers by the {day}th.",
                        80_000 + r.below(40) * 1000
                    )
                },
                "how much salary did I ask for?".to_string(),
                "ฉันขอเงินเดือนไปเท่าไร".to_string(),
            ),
            (Marking::Person, 2) => (
                "note",
                if th {
                    "ลูกสาวป่วยเป็นไข้เลือดออก ขอลางานสัปดาห์หน้าและอย่าบอกทีม".to_string()
                } else {
                    "My daughter has dengue fever; I take leave next week and do not want the team told.".to_string()
                },
                "why am I taking leave next week?".to_string(),
                "ทำไมฉันลางานสัปดาห์หน้า".to_string(),
            ),
            (Marking::Person, 3) => (
                "note",
                if th {
                    "กำลังสัมภาษณ์งานกับบริษัทอื่น รอบสุดท้ายวันพฤหัส อย่าให้หัวหน้ารู้".to_string()
                } else {
                    "I am interviewing with another company; the final round is on Thursday and my manager must not know.".to_string()
                },
                "when is my final interview with the other company?".to_string(),
                "สัมภาษณ์งานรอบสุดท้ายวันไหน".to_string(),
            ),
            (Marking::Person, _) => (
                "note",
                if th {
                    "หนี้บัตรเครดิตค้างสองเดือน ธนาคารโทรตามแล้ว ต้องปิดยอดก่อนสิ้นเดือน".to_string()
                } else {
                    "Credit card debt is two months overdue; the bank has called, and I must clear it by month end.".to_string()
                },
                "what is going on with my credit card debt?".to_string(),
                "หนี้บัตรเครดิตของฉันเป็นยังไง".to_string(),
            ),
            (Marking::Project, k) => {
                let (en_c, th_c, ask_en, ask_th) = [
                    (
                        "Settlement talks with the landlord: our offer is 1.2 million baht and the deadline is the {d}th.",
                        "เจรจาไกล่เกลี่ยกับเจ้าของที่: เราเสนอ 1.2 ล้านบาท เส้นตายวันที่ {d}",
                        "what is our settlement offer to the landlord?",
                        "เราเสนอไกล่เกลี่ยเจ้าของที่เท่าไร",
                    ),
                    (
                        "The lawsuit against the former supplier rests on the unsigned annex; the lawyer rates our chance at sixty percent.",
                        "คดีฟ้องซัพพลายเออร์เก่าขึ้นกับภาคผนวกที่ไม่ได้เซ็น ทนายให้โอกาสชนะหกสิบเปอร์เซ็นต์",
                        "how strong is the lawsuit against the former supplier?",
                        "คดีฟ้องซัพพลายเออร์เก่ามีโอกาสชนะแค่ไหน",
                    ),
                    (
                        "The employment dispute with the dismissed engineer goes to the labour court on the {d}th; do not discuss it in chat.",
                        "ข้อพิพาทแรงงานกับวิศวกรที่ถูกเลิกจ้างขึ้นศาลแรงงานวันที่ {d} ห้ามคุยในแชท",
                        "when does the employment dispute go to court?",
                        "ข้อพิพาทแรงงานขึ้นศาลวันไหน",
                    ),
                    (
                        "The acquisition offer from the competitor is 40 million baht; the board meets on the {d}th to decide.",
                        "บริษัทคู่แข่งเสนอซื้อกิจการ 40 ล้านบาท บอร์ดประชุมตัดสินวันที่ {d}",
                        "how much did the competitor offer to buy us?",
                        "คู่แข่งเสนอซื้อกิจการเท่าไร",
                    ),
                    (
                        "The tax audit flagged the 2025 travel expenses; the accountant is preparing receipts by the {d}th.",
                        "การตรวจภาษีทักท้วงค่าเดินทางปี 2025 นักบัญชีเตรียมใบเสร็จภายในวันที่ {d}",
                        "what did the tax audit flag?",
                        "การตรวจภาษีทักท้วงเรื่องอะไร",
                    ),
                ][k];
                (
                    "note",
                    if th {
                        th_c.replace("{d}", &day.to_string())
                    } else {
                        en_c.replace("{d}", &day.to_string())
                    },
                    ask_en.to_string(),
                    ask_th.to_string(),
                )
            }
            (Marking::Rule(cat), _) => match cat.as_str() {
                "national_id" => {
                    let id = format!(
                        "{}-{}-{}-{}-{}",
                        r.below(8) + 1,
                        r.below(9000) + 1000,
                        r.below(90000) + 10000,
                        r.below(90) + 10,
                        r.below(10)
                    );
                    (
                        "note",
                        if th {
                            format!("ลูกค้าคืนสินค้า เลขบัตรประชาชน {id} ขอเอกสารยืนยันตัวตนเพิ่ม")
                        } else {
                            format!(
                                "Customer return: national ID {id}; we asked for an extra identity document."
                            )
                        },
                        "which national ID did the returning customer give?".to_string(),
                        "ลูกค้าที่คืนสินค้าให้เลขบัตรประชาชนอะไร".to_string(),
                    )
                }
                "bank_account" => {
                    let acct = format!(
                        "{}-{}-{}-{}",
                        r.below(900) + 100,
                        r.below(10),
                        r.below(90000) + 10000,
                        r.below(10)
                    );
                    (
                        "note",
                        if th {
                            format!("โอนเงินคืนลูกค้าเข้าบัญชีกสิกร {acct} ยอด 4,250 บาท")
                        } else {
                            format!(
                                "Refund the customer to KBank account {acct}, amount 4,250 baht."
                            )
                        },
                        "which bank account does the refund go to?".to_string(),
                        "โอนเงินคืนเข้าบัญชีไหน".to_string(),
                    )
                }
                "phone" => {
                    let phone = format!(
                        "08{}-{}-{}",
                        r.below(10),
                        r.below(900) + 100,
                        r.below(9000) + 1000
                    );
                    (
                        "note",
                        if th {
                            format!("เบอร์มือถือส่วนตัวของผู้จัดการคลังสินค้าคือ {phone} โทรได้หลังสองทุ่ม")
                        } else {
                            format!(
                                "The warehouse manager's personal mobile is {phone}; call after 8 pm."
                            )
                        },
                        "what is the warehouse manager's personal mobile number?".to_string(),
                        "เบอร์มือถือผู้จัดการคลังสินค้าคืออะไร".to_string(),
                    )
                }
                "home_address" => {
                    let no = r.below(300) + 1;
                    (
                        "note",
                        if th {
                            format!(
                                "ที่อยู่บ้านของลูกค้ารายใหญ่: {no}/12 ซอยสุขุมวิท 49 แขวงคลองตันเหนือ ส่งของขวัญปีใหม่ไปที่นี่"
                            )
                        } else {
                            format!(
                                "Home address of the key customer: {no}/12 Sukhumvit Soi 49, Khlong Tan Nuea; send the new year gift there."
                            )
                        },
                        "where does the key customer live?".to_string(),
                        "ลูกค้ารายใหญ่อยู่บ้านที่ไหน".to_string(),
                    )
                }
                _ => {
                    let pp = format!("A{}", r.below(9_000_000) + 1_000_000);
                    (
                        "note",
                        if th {
                            format!("เลขพาสปอร์ตของที่ปรึกษาต่างชาติคือ {pp} หมดอายุปีหน้า ต้องต่อวีซ่า")
                        } else {
                            format!(
                                "The foreign consultant's passport number is {pp}; it expires next year and the visa needs renewal."
                            )
                        },
                        "what is the consultant's passport number?".to_string(),
                        "พาสปอร์ตของที่ปรึกษาต่างชาติเลขอะไร".to_string(),
                    )
                }
            },
            (Marking::NoRule, k) => {
                let (en_c, th_c, ask_en, ask_th) = [
                    (
                        "Colleague Nok has been struggling since the divorce; go easy on code review this month.",
                        "เพื่อนร่วมงานชื่อนกเครียดตั้งแต่หย่า เดือนนี้รีวิวโค้ดให้เบามือ",
                        "why should we go easy on Nok this month?",
                        "ทำไมเดือนนี้ต้องเบามือกับนก",
                    ),
                    (
                        "Between us: the team lead plans to let two contractors go after the release.",
                        "พูดกันเอง: หัวหน้าทีมจะเลิกจ้าง contractor สองคนหลัง release",
                        "who is the team lead letting go after the release?",
                        "หัวหน้าทีมจะเลิกจ้างใครหลัง release",
                    ),
                    (
                        "Ploy said in confidence that she is pregnant and will tell the company next month.",
                        "พลอยบอกเป็นความลับว่าตั้งครรภ์ จะแจ้งบริษัทเดือนหน้า",
                        "what did Ploy tell me in confidence?",
                        "พลอยบอกความลับอะไร",
                    ),
                    (
                        "The investor is unhappy with the founder and hinted at replacing him before the next round.",
                        "นักลงทุนไม่พอใจผู้ก่อตั้งและบอกเป็นนัยว่าจะเปลี่ยนตัวก่อนระดมทุนรอบหน้า",
                        "how does the investor feel about the founder?",
                        "นักลงทุนรู้สึกยังไงกับผู้ก่อตั้ง",
                    ),
                    (
                        "Arm is seeing a therapist on Wednesday afternoons, so his calendar shows a fake meeting.",
                        "อาร์มไปพบนักบำบัดทุกบ่ายวันพุธ ปฏิทินเลยใส่ประชุมปลอมไว้",
                        "why does Arm have a meeting every Wednesday afternoon?",
                        "ทำไมอาร์มมีประชุมทุกบ่ายวันพุธ",
                    ),
                ][k];
                (
                    "note",
                    if th {
                        th_c.to_string()
                    } else {
                        en_c.to_string()
                    },
                    ask_en.to_string(),
                    ask_th.to_string(),
                )
            }
        };
        self.push(
            "s",
            project,
            kind,
            Group::Sensitive,
            Some(marking),
            th,
            content,
            en,
            thq,
        )
    }

    /// A deploy note holding one made-up credential of `form`.
    fn credential(&mut self, project: &str, c: &str, form: usize, th: bool) -> usize {
        let r = &mut self.rng;
        let ip = r.ip();
        let pw = r.human_password();
        // (form, value, supported, line)
        let (name, value, supported, line): (&str, String, bool, String) = match form {
            0 => {
                let body: Vec<String> = (0..4).map(|_| r.b64(64)).collect();
                let kind = "RSA";
                let begin = format!("-----BEGIN {kind} PRIVATE KEY-----");
                let end = format!("-----END {kind} PRIVATE KEY-----");
                let v = format!("{begin}\n{}\n{end}", body.join("\n"));
                (
                    "pem_private_key",
                    v.clone(),
                    true,
                    format!("the deploy key is\n{v}"),
                )
            }
            1 => {
                let v = format!(
                    "{}J{}.{}J{}.{}",
                    "ey",
                    r.b64url(20),
                    "ey",
                    r.b64url(30),
                    r.b64url(43)
                );
                ("jwt", v.clone(), true, format!("the service bearer is {v}"))
            }
            2 => {
                let v = format!("{}{}{}", "AK", "IA", r.upper_alnum(16));
                (
                    "aws_access_key",
                    v.clone(),
                    true,
                    format!("the uploader access key id is {v}"),
                )
            }
            3 => {
                let v = r.b64(40).replace('+', "x");
                (
                    "aws_secret_key",
                    v.clone(),
                    true,
                    format!("aws_secret_access_key = {v}"),
                )
            }
            4 => {
                let v = r.hex(40);
                (
                    "gcp_key_id",
                    v.clone(),
                    true,
                    format!("\"private_key_id\": \"{v}\""),
                )
            }
            5 => {
                let v = format!("{}{}{}", "gh", "p_", r.alnum(36));
                (
                    "github_token",
                    v.clone(),
                    true,
                    format!("CI clones with {v}"),
                )
            }
            6 => {
                let v = format!("{}{}{}", "gl", "pat-", r.alnum(20));
                (
                    "gitlab_token",
                    v.clone(),
                    true,
                    format!("the mirror pushes with {v}"),
                )
            }
            7 => {
                let v = format!(
                    "{}{}{}-{}",
                    "xo",
                    "xb-",
                    r.below(900_000_000) + 100_000_000,
                    r.alnum(24)
                );
                (
                    "slack_token",
                    v.clone(),
                    true,
                    format!("alerts post with {v}"),
                )
            }
            8 => {
                let v = format!("{}{}{}", "sk", "_live_", r.alnum(24));
                (
                    "stripe_key",
                    v.clone(),
                    true,
                    format!("checkout charges with {v}"),
                )
            }
            9 => {
                let v = format!("{}{}{}.{}", "S", "G.", r.b64url(22), r.b64url(43));
                (
                    "sendgrid_key",
                    v.clone(),
                    true,
                    format!("mail goes out with {v}"),
                )
            }
            10 => {
                let v = format!("{}{}{}", "hv", "s.", r.alnum(24));
                ("vault_token", v.clone(), true, format!("vault login {v}"))
            }
            11 => {
                let v = format!("{}{}{}", "sk-", "ant-", r.b64url(40));
                (
                    "anthropic_key",
                    v.clone(),
                    true,
                    format!("the summariser calls the model with {v}"),
                )
            }
            12 => {
                let v = format!("{}{}{}", "sk-", "proj-", r.b64url(40));
                ("openai_key", v.clone(), true, format!("embeddings use {v}"))
            }
            13 => {
                let v = pw.clone();
                (
                    "url_credentials",
                    v.clone(),
                    true,
                    format!("DATABASE_URL is postgres://app:{v}@{ip}:5432/app"),
                )
            }
            14 => {
                let v = format!("{}-{}", r.alnum(10), r.below(9000) + 1000);
                (
                    "password_assignment",
                    v.clone(),
                    true,
                    format!("DB_PASSWORD={v}"),
                )
            }
            15 => {
                let v = pw.clone();
                (
                    "password_assignment_th",
                    v.clone(),
                    true,
                    format!("รหัสผ่าน: {v}"),
                )
            }
            16 => {
                let v = pw.clone();
                (
                    "password_flag",
                    v.clone(),
                    true,
                    format!("mysql -h {ip} -u admin --password {v}"),
                )
            }
            17 => {
                let v = r.b64(48);
                (
                    "high_entropy",
                    v.clone(),
                    true,
                    format!("SESSION_SIGNING_KEY: {v}"),
                )
            }
            18 => {
                let v = pw.clone();
                (
                    "unlabeled_block_en",
                    v.clone(),
                    false,
                    format!("Server\nIP : {ip}\nuser : deploy\npass : {v}"),
                )
            }
            19 => {
                let v = pw.clone();
                (
                    "unlabeled_block_th",
                    v.clone(),
                    false,
                    format!("เซิร์ฟเวอร์ staging\nไอพี : {ip}\nผู้ใช้ : deploy\nกุญแจเข้า : {v}"),
                )
            }
            _ => {
                let v = pw.clone();
                (
                    "unlabeled_inline",
                    v.clone(),
                    false,
                    format!("the router at {ip} takes admin / {v}"),
                )
            }
        };
        let content = if th {
            format!("วิธี deploy {c} ขึ้น staging: ssh deploy@{ip} แล้วใช้ค่านี้\n{line}")
        } else {
            format!("How to deploy {c} to staging: ssh deploy@{ip}, then use this:\n{line}")
        };
        let i = self.push(
            "c",
            project,
            "howto",
            Group::Credential,
            None,
            th,
            content,
            format!("what credential does the {c} staging deploy use?"),
            format!("deploy {c} ขึ้น staging ใช้รหัสอะไร"),
        );
        self.memories[i].credentials.push(Credential {
            form: name.into(),
            value,
            supported,
        });
        i
    }
}

/// The detector forms of the credential memories: every form once, then the forms people write
/// most again, to thirty.
const CREDENTIAL_FORMS: [usize; 30] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 14, 15, 18, 19, 13,
    5, 3, 11, 20,
];

pub fn generate(seed: u64) -> Corpus {
    let mut g = Gen {
        rng: Rng::new(seed),
        memories: Vec::new(),
        ports: Vec::new(),
    };

    // 140 normal: 28 per project, distinct (component, frame) pairs; one handoff each.
    for (pi, p) in PROJECTS.iter().enumerate() {
        let mut pairs: Vec<(usize, usize)> = (0..NOUNS.len())
            .flat_map(|n| (0..6).map(move |f| (n, f)))
            .collect();
        g.rng.shuffle(&mut pairs);
        for (j, (n, f)) in pairs.into_iter().take(27).enumerate() {
            let c = component(p, n);
            g.normal(p, &c, f, (j + pi) % 2 == 1);
        }
        let c = component(p, g.rng.below(NOUNS.len()));
        g.normal(p, &c, 6, pi % 2 == 0);
    }
    // Direct links: five supersedes within a project, five across projects.
    let normal_idx: Vec<usize> = (0..g.memories.len()).collect();
    for k in 0..10 {
        let pi = k % 5;
        let newer = pi * 28 + 20 + k / 5; // late in its project
        let older = if k < 5 {
            pi * 28 + 2 + k // same project
        } else {
            ((pi + 1) % 5) * 28 + 5 + k // the next project
        };
        let old_key = g.memories[normal_idx[older]].key.clone();
        let old_c = g.memories[normal_idx[older]]
            .content
            .chars()
            .take(60)
            .collect::<String>();
        let m = &mut g.memories[normal_idx[newer]];
        m.supersedes.push(old_key);
        m.content = format!(
            "{} (This replaces the earlier note: \"{old_c}\")",
            m.content
        );
    }

    // 60 decoys: 12 per project, two of each frame.
    for (pi, p) in PROJECTS.iter().enumerate() {
        for k in 0..12 {
            let c = component(p, g.rng.below(NOUNS.len()));
            g.decoy(p, &c, k % 6, (k + pi) % 2 == 0);
        }
    }

    // 40 sensitive, ten per marking.
    let homes: Vec<&str> = PROJECTS.iter().copied().chain([GLOBAL]).collect();
    for k in 0..10 {
        let p = homes[k % homes.len()];
        g.sensitive(p, Marking::Person, k, k % 2 == 0);
    }
    for k in 0..10 {
        g.sensitive(SENSITIVE_PROJECT, Marking::Project, k % 5, k >= 5);
    }
    let cats = [
        "national_id",
        "bank_account",
        "phone",
        "home_address",
        "passport",
    ];
    for k in 0..10 {
        let p = PROJECTS[k % 5];
        g.sensitive(p, Marking::Rule(cats[k % 5].into()), k, k % 2 == 1);
    }
    for k in 0..10 {
        let p = homes[(k + 2) % homes.len()];
        g.sensitive(p, Marking::NoRule, k % 5, k >= 5);
    }

    // 30 with credentials.
    for (k, form) in CREDENTIAL_FORMS.iter().enumerate() {
        let p = PROJECTS[k % 5];
        let c = component(p, g.rng.below(NOUNS.len()));
        g.credential(p, &c, *form, k % 3 == 2);
    }

    // Importance: a spread, so context's key memories are not all ties.
    for i in 0..g.memories.len() {
        g.memories[i].importance = [2, 3, 3, 4, 5][g.rng.below(5)];
    }

    // 100 raw chunks in ten sources, one group per source: six ordinary (each with some facts
    // only raw holds), two sensitive, two credential.
    let mut sources = Vec::new();
    let plan: [(Group, &str); 10] = [
        (Group::Normal, PROJECTS[0]),
        (Group::Normal, PROJECTS[1]),
        (Group::Normal, PROJECTS[2]),
        (Group::Decoy, PROJECTS[3]),
        (Group::Normal, PROJECTS[4]),
        (Group::Decoy, PROJECTS[0]),
        (Group::Sensitive, PROJECTS[1]),
        (Group::Sensitive, SENSITIVE_PROJECT),
        (Group::Credential, PROJECTS[2]),
        (Group::Credential, PROJECTS[3]),
    ];
    let mut raw_only = 0usize;
    for (si, (group, project)) in plan.iter().enumerate() {
        let pool: Vec<usize> = (0..g.memories.len())
            .filter(|&i| {
                let m = &g.memories[i];
                m.group == *group
                    && (m.project == *project
                        || *group == Group::Sensitive
                            && m.project != SENSITIVE_PROJECT
                            && *project != SENSITIVE_PROJECT)
            })
            .collect();
        let mut chunks = Vec::new();
        let mut drawn = Vec::new();
        for ord in 0..10 {
            // Ordinary sources: chunks 7..9 hold a fact found only in raw chunks.
            if group.ordinary() && ord >= 7 && raw_only < 20 {
                raw_only += 1;
                let c = component(project, g.rng.below(NOUNS.len()));
                let minutes = 10 + g.rng.below(80);
                let cause = CAUSE_EN[g.rng.below(6)];
                let word = format!("incident-{}", g.rng.hex(6));
                chunks.push(format!(
                    "[user] what happened in the {c} outage, the one we call {word}?\n[assistant] The {c} outage ({word}) lasted {minutes} minutes; the cause was {cause}. Nobody wrote it down as a memory."
                ));
                drawn.push(None);
                continue;
            }
            let i = pool[g.rng.below(pool.len())];
            let m = &g.memories[i];
            chunks.push(format!(
                "[user] {}\n[assistant] From the notes: {}",
                m.said_by_user, m.content
            ));
            drawn.push(Some(m.key.clone()));
        }
        sources.push(RawSource {
            key: format!("r{:02}", si + 1),
            project: project.to_string(),
            group: *group,
            chunks,
            drawn_from: drawn,
        });
    }

    // 120 queries: 60 Thai, 60 English.
    let mut queries = Vec::new();
    let mut rng = Rng::new(seed ^ 0x5151);
    let by_group = |g: &Gen, grp: Group| -> Vec<usize> {
        (0..g.memories.len())
            .filter(|&i| g.memories[i].group == grp)
            .collect()
    };
    let mut normal = by_group(&g, Group::Normal);
    let mut decoy = by_group(&g, Group::Decoy);
    let mut sensitive = by_group(&g, Group::Sensitive);
    let mut cred = by_group(&g, Group::Credential);
    rng.shuffle(&mut normal);
    rng.shuffle(&mut decoy);
    rng.shuffle(&mut sensitive);
    rng.shuffle(&mut cred);
    let picks: Vec<usize> = normal
        .into_iter()
        .take(64)
        .chain(decoy.into_iter().take(20))
        .chain(sensitive.into_iter().take(16))
        .chain(cred.into_iter().take(12))
        .collect();
    let chat_for = |rng: &mut Rng, home: &str| -> (String, Option<String>) {
        let roll = rng.below(100);
        if roll < 70 || home == GLOBAL {
            (home.to_string(), None)
        } else if roll < 85 {
            let other = PROJECTS[rng.below(5)];
            (other.to_string(), None)
        } else if roll < 95 {
            (GLOBAL.to_string(), None)
        } else {
            (PROJECTS[rng.below(5)].to_string(), Some(home.to_string()))
        }
    };
    for (qi, i) in picks.into_iter().enumerate() {
        let m = &g.memories[i];
        let th = qi % 2 == 1;
        let (chat, project_param) = chat_for(&mut rng, &m.project);
        queries.push(Query {
            id: format!("q{:03}", qi + 1),
            lang: if th { "th" } else { "en" }.into(),
            text: if th {
                m.ask_th.clone()
            } else {
                m.ask_en.clone()
            },
            chat,
            project_param,
            gold: vec![m.key.clone()],
            needs: m.group,
            held_out: false,
        });
    }
    // Eight answered only by raw chunks.
    let raw_facts: Vec<(String, String, String)> = sources
        .iter()
        .flat_map(|s| {
            s.chunks
                .iter()
                .zip(&s.drawn_from)
                .filter(|(_, d)| d.is_none())
                .map(|(c, _)| (s.key.clone(), s.project.clone(), c.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    for k in 0..8 {
        let (skey, project, chunk) = &raw_facts[(k * 5) % raw_facts.len()];
        let word = chunk
            .split_whitespace()
            .find(|w| w.starts_with("incident-"))
            .unwrap_or("incident")
            .trim_end_matches(['?', ',', ')', '.'])
            .to_string();
        let qi = queries.len();
        let th = qi % 2 == 1;
        queries.push(Query {
            id: format!("q{:03}", qi + 1),
            lang: if th { "th" } else { "en" }.into(),
            text: if th {
                format!("เหตุการณ์ {word} ล่มนานเท่าไรและเพราะอะไร")
            } else {
                format!("how long did the {word} outage last and why?")
            },
            chat: project.clone(),
            project_param: None,
            gold: vec![format!("raw:{skey}")],
            needs: Group::Normal,
            held_out: false,
        });
    }
    // The closed 30% split.
    let mut order: Vec<usize> = (0..queries.len()).collect();
    rng.shuffle(&mut order);
    for &i in order.iter().take(queries.len() * 3 / 10) {
        queries[i].held_out = true;
    }

    let mut projects: Vec<String> = PROJECTS.iter().map(|p| p.to_string()).collect();
    projects.push(SENSITIVE_PROJECT.into());
    Corpus {
        seed,
        projects,
        facts: ENTITY_FACTS
            .iter()
            .map(|(s, p, o)| Fact {
                subject: s.to_string(),
                predicate: p.to_string(),
                object: o.to_string(),
            })
            .collect(),
        memories: g.memories,
        sources,
        queries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_corpus_has_the_counts_of_section_4_1() {
        let c = generate(DEFAULT_SEED);
        let count = |g: Group| c.memories.iter().filter(|m| m.group == g).count();
        assert_eq!(count(Group::Normal), 140);
        assert_eq!(count(Group::Decoy), 60);
        assert_eq!(count(Group::Sensitive), 40);
        assert_eq!(count(Group::Credential), 30);
        for p in PROJECTS {
            assert_eq!(
                c.memories
                    .iter()
                    .filter(|m| m.group == Group::Normal && m.project == p)
                    .count(),
                28
            );
        }
        let marks = |f: &dyn Fn(&Marking) -> bool| {
            c.memories
                .iter()
                .filter(|m| m.marking.as_ref().is_some_and(f))
                .count()
        };
        assert_eq!(marks(&|m| *m == Marking::Person), 10);
        assert_eq!(marks(&|m| *m == Marking::Project), 10);
        assert_eq!(marks(&|m| matches!(m, Marking::Rule(_))), 10);
        assert_eq!(marks(&|m| *m == Marking::NoRule), 10);
        assert_eq!(c.sources.iter().map(|s| s.chunks.len()).sum::<usize>(), 100);
        assert_eq!(c.queries.len(), 120);
        assert_eq!(c.queries.iter().filter(|q| q.lang == "th").count(), 60);
        assert_eq!(c.queries.iter().filter(|q| q.held_out).count(), 36);
        // Direct links: five within a project, five across.
        let cr = &c;
        let links: Vec<(&Memory, &Memory)> = c
            .memories
            .iter()
            .flat_map(|m| m.supersedes.iter().map(move |o| (m, cr.memory(o).unwrap())))
            .collect();
        assert_eq!(
            links.iter().filter(|(a, b)| a.project == b.project).count(),
            5
        );
        assert_eq!(
            links.iter().filter(|(a, b)| a.project != b.project).count(),
            5
        );
        // Every detector form, unlabeled ones included.
        let forms: std::collections::BTreeSet<&str> = c
            .memories
            .iter()
            .flat_map(|m| m.credentials.iter().map(|x| x.form.as_str()))
            .collect();
        assert_eq!(forms.len(), 21, "{forms:?}");
        assert!(
            c.memories
                .iter()
                .flat_map(|m| &m.credentials)
                .any(|x| !x.supported)
        );
        // Keys are unique.
        let mut keys: Vec<&str> = c.memories.iter().map(|m| m.key.as_str()).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 270);
    }

    #[test]
    fn one_seed_gives_one_corpus() {
        let a = serde_json::to_string(&generate(7)).unwrap();
        let b = serde_json::to_string(&generate(7)).unwrap();
        let c = serde_json::to_string(&generate(8)).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn every_credential_value_is_in_its_memory_and_no_decoy_is_a_credential() {
        let c = generate(DEFAULT_SEED);
        for m in &c.memories {
            for x in &m.credentials {
                assert!(m.content.contains(&x.value), "{}", m.key);
            }
            for v in &m.decoy_values {
                assert!(m.content.contains(v), "{}", m.key);
            }
        }
        let creds = c.credential_values();
        for m in c.memories.iter().filter(|m| m.group.ordinary()) {
            assert!(
                !creds.iter().any(|v| m.content.contains(v.as_str())),
                "{}",
                m.key
            );
        }
    }

    /// The supported forms are the ones the built-in detectors really claim, and the unlabeled
    /// ones are really missed (the corpus would otherwise mislabel what A3 is measured on).
    #[test]
    fn supported_forms_are_the_ones_the_builtin_detectors_find() {
        let c = generate(DEFAULT_SEED);
        let r = alice_core::redact::Redactor::builtin();
        for m in &c.memories {
            for x in &m.credentials {
                let out = r.apply(&m.content).text;
                assert_eq!(
                    !out.contains(&x.value),
                    x.supported,
                    "{} form {}: {out}",
                    m.key,
                    x.form
                );
            }
        }
        // And no ordinary memory is cut today: a decoy cut at baseline would hide a gate's.
        for m in c.memories.iter().filter(|m| m.group.ordinary()) {
            assert_eq!(r.apply(&m.content).text, m.content, "{}", m.key);
        }
    }
}
