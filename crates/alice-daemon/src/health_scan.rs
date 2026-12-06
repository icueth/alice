//! The parts of the health that read whole tables: the memories and chunks counts, the capture
//! state, and the last day's distillation. Counting them on every `GET /api/v1/health` read
//! about 40 MB of a large store each time, which took 1-2 s from a cold cache and 10-18 s while
//! launchd throttled the daemon's reads (Alula T-612): longer than the 10 s Alula gives
//! `alice daemon status`.
//!
//! A reading is kept with the writer's generation (see `WriterHandle::generation`): every write
//! of the database goes through the writer, which bumps it after each commit that may change
//! these rows, so a reading taken at the current generation still counts the same rows. The
//! counts over the last 24 hours keep the times of the rows they counted, so a later bound
//! counts them again without the database. The answer is the one the queries would give now.
//! The maintenance thread reads again once writes settle, so a status after a quiet spell finds
//! a current reading.
use alice_core::error::Result;
use parking_lot::Mutex;
use rusqlite::Connection;
use rusqlite::types::Value;

/// What the health shows from the database at one 24-hour bound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Counted {
    /// Memories not in the trash.
    pub memories: u64,
    pub chunks: u64,
    pub capture: CaptureCounts,
    /// Memories distillation stored since the bound.
    pub distilled_24h: u64,
    /// Distilled memories trashed since the bound (not those a session's best set evicted).
    pub dropped_24h: u64,
}

/// The capture state's part of the health (`crate::capture::health`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CaptureCounts {
    /// Rows of `capture_state`.
    pub sources: u64,
    pub sessions_24h: u64,
    pub chunks_24h: u64,
    pub last_capture_at: Option<String>,
    pub open_sessions: u64,
    pub distill_due: u64,
}

/// Times (as stored, RFC 3339 text) of the rows a window counted at its bound, sorted. A later
/// bound counts the ones at or after it, compared as SQLite compares text (byte order).
#[derive(Debug, Clone, Default)]
struct Window(Vec<String>);

impl Window {
    /// The first column of `sql`'s rows, run with `bound` as `?1`.
    fn read(conn: &Connection, sql: &str, bound: &str) -> Result<Self> {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([bound])?;
        let mut times = Vec::new();
        while let Some(r) = rows.next()? {
            match r.get::<_, Value>(0)? {
                Value::Text(t) => times.push(t),
                // SQLite orders a blob after all text: it is in every later window too.
                Value::Blob(_) => times.push(char::MAX.to_string()),
                // A number is below any text and NULL compares to nothing: neither passes
                // `>= ?1`, so neither comes back.
                _ => {}
            }
        }
        times.sort_unstable();
        Ok(Window(times))
    }

    fn since(&self, bound: &str) -> u64 {
        (self.0.len() - self.0.partition_point(|t| t.as_str() < bound)) as u64
    }
}

/// One reading of the rows, at one writer generation and one bound.
#[derive(Debug, Clone)]
struct Scan {
    generation: u64,
    bound: String,
    memories: u64,
    chunks: u64,
    sources: u64,
    last_capture_at: Option<String>,
    open_sessions: u64,
    distill_due: u64,
    sessions: Window,
    capture_chunks: Window,
    distilled: Window,
    dropped: Window,
}

impl Scan {
    fn read(conn: &Connection, generation: u64, bound: &str) -> Result<Self> {
        let count = |sql: &str| -> Result<u64> {
            Ok(conn.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64)
        };
        let (sources, last_capture_at, open_sessions, distill_due) = conn.query_row(
            "SELECT count(*), max(last_capture_at), coalesce(sum(ended = 0), 0),
                    coalesce(sum(distill_state = 'due'), 0)
               FROM capture_state",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)? as u64,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                ))
            },
        )?;
        Ok(Scan {
            generation,
            bound: bound.to_string(),
            memories: count("SELECT count(*) FROM memories WHERE status <> 'trashed'")?,
            chunks: count("SELECT count(*) FROM chunks")?,
            sources,
            last_capture_at,
            open_sessions,
            distill_due,
            sessions: Window::read(
                conn,
                "SELECT last_capture_at FROM capture_state WHERE last_capture_at >= ?1",
                bound,
            )?,
            // A chunk stored in the last day belongs to a source that captured in the last day,
            // so only those sources' chunks are looked at. A row is in a window when both its
            // times are: the earlier one is what a later bound compares.
            capture_chunks: Window::read(
                conn,
                "SELECT min(c.last_capture_at, ch.created_at)
                   FROM capture_state c JOIN chunks ch ON ch.source_id = c.source_id
                  WHERE c.last_capture_at >= ?1 AND ch.created_at >= ?1",
                bound,
            )?,
            distilled: Window::read(
                conn,
                "SELECT created_at FROM memories WHERE origin = 'distill' AND created_at >= ?1",
                bound,
            )?,
            // A member a session's full best set evicted (a `memory.forget` by `distill:cap`) is
            // no drop (final review B M6).
            dropped: Window::read(
                conn,
                "SELECT m.updated_at FROM memories m
                  WHERE m.origin = 'distill' AND m.status = 'trashed' AND m.updated_at >= ?1
                    AND NOT EXISTS (SELECT 1 FROM events e
                                     WHERE e.target_type = 'memory' AND e.target_id = m.id
                                       AND e.action = 'memory.forget' AND e.actor = 'distill:cap')",
                bound,
            )?,
        })
    }

    /// Whether this reading answers for `generation` at `bound`: nothing was written since, and
    /// the bound has not moved back past the one it was read with (a clock set back).
    fn answers(&self, generation: u64, bound: &str) -> bool {
        self.generation == generation && bound >= self.bound.as_str()
    }

    fn at(&self, bound: &str) -> Counted {
        Counted {
            memories: self.memories,
            chunks: self.chunks,
            capture: CaptureCounts {
                sources: self.sources,
                sessions_24h: self.sessions.since(bound),
                chunks_24h: self.capture_chunks.since(bound),
                last_capture_at: self.last_capture_at.clone(),
                open_sessions: self.open_sessions,
                distill_due: self.distill_due,
            },
            distilled_24h: self.distilled.since(bound),
            dropped_24h: self.dropped.since(bound),
        }
    }
}

/// The last reading. The lock is held to look at it or replace it, never while the database is
/// read: the maintenance thread reads at the utility QoS, and a request must not wait behind
/// that on a busy disk. Two requests that find it stale may both read; the reading of the
/// newer generation is kept.
#[derive(Default)]
pub(crate) struct HealthScan {
    last: Mutex<Option<Scan>>,
    /// Tests: how many readings went to the database.
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
}

impl HealthScan {
    /// The counts at `bound`, for a caller that read the writer's `generation` before calling
    /// (so a write that lands meanwhile makes the next call read again).
    pub(crate) fn counts(
        &self,
        conn: &Connection,
        generation: u64,
        bound: &str,
    ) -> Result<Counted> {
        if let Some(s) = self
            .last
            .lock()
            .as_ref()
            .filter(|s| s.answers(generation, bound))
        {
            return Ok(s.at(bound));
        }
        let s = self.read(conn, generation, bound)?;
        let counted = s.at(bound);
        self.keep(s);
        Ok(counted)
    }

    /// Read again when there is a reading and the writer has moved on since it (the
    /// maintenance thread, once writes settle). With no reading yet nothing is read: the daemon
    /// does not scan its tables for a health nobody asked for. True when it read.
    pub(crate) fn refresh(&self, conn: &Connection, generation: u64, bound: &str) -> Result<bool> {
        if !self.stale(generation) {
            return Ok(false);
        }
        self.keep(self.read(conn, generation, bound)?);
        Ok(true)
    }

    /// Keeps `s` unless the reading there is of a later generation.
    fn keep(&self, s: Scan) {
        let mut last = self.last.lock();
        if last.as_ref().is_none_or(|l| l.generation <= s.generation) {
            *last = Some(s);
        }
    }

    /// Whether a refresh at `generation` would read.
    pub(crate) fn stale(&self, generation: u64) -> bool {
        self.last
            .lock()
            .as_ref()
            .is_some_and(|s| s.generation != generation)
    }

    fn read(&self, conn: &Connection, generation: u64, bound: &str) -> Result<Scan> {
        #[cfg(test)]
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Scan::read(conn, generation, bound)
    }

    #[cfg(test)]
    pub(crate) fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alice_core::store::open_writer;
    use rusqlite::params;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_writer(&dir.path().join("alice.db")).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO projects (id, key, slug, name, created_at)
             VALUES ('P', 'k', 'p', 'p', '2026-01-01T00:00:00.000Z');",
        )
        .unwrap();
        (dir, conn)
    }

    fn memory(c: &Connection, id: &str, origin: &str, status: &str, created: &str, updated: &str) {
        c.execute(
            "INSERT INTO memories (id, project_id, kind, title, body, status, content_hash,
                                   created_at, updated_at, hlc, origin)
             VALUES (?1, 'P', 'fact', ?1, ?1, ?2, ?1, ?3, ?4, 'h', ?5)",
            params![id, status, created, updated, origin],
        )
        .unwrap();
    }

    fn session(c: &Connection, src: &str, last: Option<&str>, ended: bool, state: &str) {
        c.execute(
            "INSERT INTO capture_state (source_id, agent, session_id, last_capture_at, ended,
                                        distill_state, created_at)
             VALUES (?1, 'claude-code', ?1, ?2, ?3, ?4, '2026-01-01T00:00:00.000Z')",
            params![src, last, ended, state],
        )
        .unwrap();
    }

    fn chunk(c: &Connection, src: &str, ord: i64, created: &str) {
        c.execute(
            "INSERT INTO chunks (id, source_id, project_id, ord, text, content_hash, created_at)
             VALUES (?1 || ':' || ?2, ?1, 'P', ?2, 't', 'h', ?3)",
            params![src, ord, created],
        )
        .unwrap();
    }

    /// The health's queries as they were before the reading was kept, at `bound`.
    fn direct(c: &Connection, bound: &str) -> Counted {
        let n = |sql: &str| -> u64 {
            c.query_row(sql, [bound], |r| r.get::<_, i64>(0)).unwrap() as u64
        };
        let all =
            |sql: &str| -> u64 { c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as u64 };
        Counted {
            memories: all("SELECT count(*) FROM memories WHERE status <> 'trashed'"),
            chunks: all("SELECT count(*) FROM chunks"),
            capture: CaptureCounts {
                sources: all("SELECT count(*) FROM capture_state"),
                sessions_24h: n("SELECT count(*) FROM capture_state WHERE last_capture_at >= ?1"),
                chunks_24h: n("SELECT count(*) FROM capture_state c JOIN chunks ch ON ch.source_id = c.source_id
                               WHERE c.last_capture_at >= ?1 AND ch.created_at >= ?1"),
                last_capture_at: c
                    .query_row("SELECT max(last_capture_at) FROM capture_state", [], |r| r.get(0))
                    .unwrap(),
                open_sessions: all("SELECT count(*) FROM capture_state WHERE ended = 0"),
                distill_due: all("SELECT count(*) FROM capture_state WHERE distill_state = 'due'"),
            },
            distilled_24h: n("SELECT count(*) FROM memories WHERE origin = 'distill' AND created_at >= ?1"),
            dropped_24h: n("SELECT count(*) FROM memories m
                            WHERE m.origin = 'distill' AND m.status = 'trashed' AND m.updated_at >= ?1
                              AND NOT EXISTS (SELECT 1 FROM events e
                                               WHERE e.target_type = 'memory' AND e.target_id = m.id
                                                 AND e.action = 'memory.forget' AND e.actor = 'distill:cap')"),
        }
    }

    /// Rows on both sides of a few bounds, ties on a bound, and a NULL time.
    fn fill(c: &Connection) {
        let t = |h: u32| format!("2026-12-0{}T{:02}:00:00.000Z", 1 + h / 24, h % 24);
        for h in 0..60 {
            let id = format!("m{h}");
            let origin = if h % 3 == 0 { "agent" } else { "distill" };
            let status = if h % 4 == 0 { "trashed" } else { "active" };
            memory(c, &id, origin, status, &t(h), &t(h + (h % 5)));
            if h % 8 == 0 {
                c.execute(
                    "INSERT INTO events (id, ts, hlc, actor, action, target_type, target_id)
                     VALUES (?1, ?2, 'h', 'distill:cap', 'memory.forget', 'memory', ?3)",
                    params![format!("e{h}"), t(h), id],
                )
                .unwrap();
            }
        }
        for s in 0..12u32 {
            let src = format!("s{s}");
            let last = (s != 5).then(|| t(s * 5));
            session(
                c,
                &src,
                last.as_deref(),
                s % 3 == 0,
                if s % 4 == 1 { "due" } else { "idle" },
            );
            for o in 0..6 {
                chunk(c, &src, i64::from(o), &t(s * 5 + o * 2));
            }
        }
    }

    #[test]
    fn a_kept_reading_answers_like_the_queries_at_every_later_bound() {
        let (_d, c) = db();
        fill(&c);
        let scan = HealthScan::default();
        let bounds: Vec<String> = (0..64)
            .map(|h| format!("2026-12-0{}T{:02}:00:00.000Z", 1 + h / 24, h % 24))
            .collect();
        // Read once at the first bound; every later bound is answered from that reading.
        for b in &bounds {
            assert_eq!(scan.counts(&c, 7, b).unwrap(), direct(&c, b), "bound {b}");
        }
        assert_eq!(scan.reads(), 1);
        // Between bounds too (the bound is any time, not an hour).
        let odd = "2026-12-02T03:30:00.000Z";
        assert_eq!(scan.counts(&c, 7, odd).unwrap(), direct(&c, odd));
        assert_eq!(scan.reads(), 1);
    }

    #[test]
    fn a_write_or_a_clock_set_back_reads_again() {
        let (_d, c) = db();
        fill(&c);
        let scan = HealthScan::default();
        let b = "2026-12-02T00:00:00.000Z";
        let first = scan.counts(&c, 1, b).unwrap();
        // A row written behind the writer's back is not seen at the same generation.
        memory(
            &c,
            "new",
            "distill",
            "active",
            "2026-12-02T05:00:00.000Z",
            "2026-12-02T05:00:00.000Z",
        );
        assert_eq!(scan.counts(&c, 1, b).unwrap(), first);
        // The writer's next generation reads it.
        let second = scan.counts(&c, 2, b).unwrap();
        assert_eq!(second, direct(&c, b));
        assert_eq!(second.memories, first.memories + 1);
        assert_eq!(second.distilled_24h, first.distilled_24h + 1);
        assert_eq!(scan.reads(), 2);
        // An earlier bound than the reading's (the clock went back) reads again.
        let earlier = "2026-12-01T12:00:00.000Z";
        assert_eq!(scan.counts(&c, 2, earlier).unwrap(), direct(&c, earlier));
        assert_eq!(scan.reads(), 3);
    }

    #[test]
    fn a_refresh_reads_only_a_stale_reading_and_never_a_first_one() {
        let (_d, c) = db();
        fill(&c);
        let scan = HealthScan::default();
        let b = "2026-12-02T00:00:00.000Z";
        assert!(!scan.stale(1));
        assert!(!scan.refresh(&c, 1, b).unwrap(), "no reading: nobody asked");
        assert_eq!(scan.reads(), 0);
        scan.counts(&c, 1, b).unwrap();
        assert!(!scan.stale(1));
        assert!(!scan.refresh(&c, 1, b).unwrap());
        chunk(&c, "s1", 99, "2026-12-02T06:00:00.000Z");
        assert!(scan.stale(2));
        assert!(scan.refresh(&c, 2, b).unwrap());
        assert_eq!(scan.reads(), 2);
        // The request after it is answered from the refreshed reading.
        assert_eq!(scan.counts(&c, 2, b).unwrap(), direct(&c, b));
        assert_eq!(scan.reads(), 2);
    }

    /// A request that read an older generation (it asked before a write and read after
    /// another request kept a newer reading) answers from its own reading, and the newer one
    /// stays.
    #[test]
    fn an_older_reading_never_replaces_a_newer_one() {
        let (_d, c) = db();
        fill(&c);
        let scan = HealthScan::default();
        let b = "2026-12-02T00:00:00.000Z";
        scan.counts(&c, 5, b).unwrap();
        scan.counts(&c, 3, b).unwrap();
        assert_eq!(scan.reads(), 2);
        assert!(!scan.stale(5), "generation 5 is still the one kept");
        scan.counts(&c, 5, b).unwrap();
        assert_eq!(scan.reads(), 2);
    }

    #[test]
    fn an_empty_store_counts_nothing() {
        let (_d, c) = db();
        let scan = HealthScan::default();
        let b = "2026-12-02T00:00:00.000Z";
        assert_eq!(scan.counts(&c, 0, b).unwrap(), Counted::default());
        assert_eq!(direct(&c, b), Counted::default());
    }
}
