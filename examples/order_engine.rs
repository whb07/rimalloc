//! An order-processing engine for comparing allocators, or allocator settings,
//! on work whose results can be checked.
//!
//! ```sh
//! cargo build --release --example order_engine --features std
//! LD_PRELOAD=librimalloc.so target/release/examples/order_engine JOB [THREADS] [SCALE]
//! ```
//!
//! It uses the system allocator, so `LD_PRELOAD` decides what is measured. The
//! jobs differ in which thread uses the memory another one allocated:
//!
//! - `partitioned`: each thread owns a part of a session store and serves it.
//! - `analytics`: threads parse orders and group them by user, then hand the
//!   groups to other threads, which merge them into a report.
//! - `store`: one session store, where any thread serves any session.
//! - `pipeline`: every order is parsed by one thread, given a receipt by a second,
//!   and accounted and freed by a third.
//!
//! No thread is pinned. Every job checks its result against totals computed from
//! the order and request numbers alone, without the text, the parser or the
//! stores; a mismatch ends the program with status 1.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::hint::black_box;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Mutex, RwLock};
use std::thread;
use std::time::Instant;

// ---------------------------------------------------------------- numbers

/// The splitmix64 finalizer: all "random" choices are functions of a number.
fn mix(x: u64) -> u64 {
    let x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A number below `n`, with small ones far more likely (popular users and keys).
fn skewed(random: u64, n: u64) -> u64 {
    let unit = (random >> 11) as f64 / (1u64 << 53) as f64;
    ((unit * unit * n as f64) as u64).min(n - 1)
}

fn checksum(bytes: &[u8]) -> u64 {
    let words = bytes.chunks_exact(8);
    let tail = words.remainder();
    let step = |sum: u64, word: u64| {
        (sum ^ word)
            .wrapping_mul(0x0000_0100_0000_01B3)
            .rotate_left(23)
    };
    let sum = words.fold(bytes.len() as u64, |sum, word| {
        step(sum, u64::from_le_bytes(word.try_into().unwrap()))
    });
    tail.iter()
        .fold(sum, |sum, &byte| step(sum, u64::from(byte)))
}

// ------------------------------------------------------------------- JSON

#[derive(Debug)]
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn parse(text: &str) -> Option<Self> {
        let mut parser = Parser { text, at: 0 };
        let value = parser.value()?;
        parser.skip_space();
        (parser.at == text.len()).then_some(value)
    }

    fn take(&mut self, name: &str) -> Option<Self> {
        let Self::Object(members) = self else {
            return None;
        };
        let member = members.iter_mut().find(|(key, _)| key == name)?;
        Some(std::mem::replace(&mut member.1, Self::Null))
    }

    fn take_text(&mut self, name: &str) -> Option<String> {
        match self.take(name)? {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    fn take_number(&mut self, name: &str) -> Option<u64> {
        match self.take(name)? {
            Self::Number(number) => Some(number as u64),
            _ => None,
        }
    }
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.skip_space();
        (self.peek()? == byte).then(|| self.at += 1)
    }

    fn word(&mut self, word: &str, value: Json) -> Option<Json> {
        self.text[self.at..].starts_with(word).then(|| {
            self.at += word.len();
            value
        })
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.at..];
            let plain = rest.find(['"', '\\'])?;
            out.push_str(&rest[..plain]);
            self.at += plain + 1;
            if rest.as_bytes()[plain] == b'"' {
                return Some(out);
            }
            out.push(match self.peek()? {
                b'n' => '\n',
                escaped @ (b'"' | b'\\' | b'/') => char::from(escaped),
                _ => return None,
            });
            self.at += 1;
        }
    }

    fn value(&mut self) -> Option<Json> {
        self.skip_space();
        match self.peek()? {
            b'{' => {
                self.at += 1;
                let mut members = Vec::new();
                while self.eat(b'}').is_none() {
                    if !members.is_empty() {
                        self.eat(b',')?;
                    }
                    let key = self.string()?;
                    self.eat(b':')?;
                    members.push((key, self.value()?));
                }
                Some(Json::Object(members))
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                while self.eat(b']').is_none() {
                    if !items.is_empty() {
                        self.eat(b',')?;
                    }
                    items.push(self.value()?);
                }
                Some(Json::List(items))
            }
            b'"' => self.string().map(Json::Text),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            b'n' => self.word("null", Json::Null),
            _ => {
                let rest = &self.text[self.at..];
                let is_number = |c: char| c.is_ascii_digit() || "+-.eE".contains(c);
                let len = rest.find(|c| !is_number(c)).unwrap_or(rest.len());
                self.at += len;
                rest[..len].parse().ok().map(Json::Number)
            }
        }
    }
}

// ----------------------------------------------------------------- orders

const USERS: u64 = 200_000;
const ITEMS: u64 = 5_000;
const TAGS: [&str; 6] = ["gift", "express", "fragile", "repeat", "coupon", "bulk"];
const WORDS: [&str; 8] = [
    "please",
    "leave",
    "the \"parcel\"",
    "with",
    "a neighbour",
    "or",
    "call\nfirst",
    "thanks",
];

#[derive(Debug)]
struct Order {
    user: u64,
    item: u64,
    quantity: u64,
    cents: u64,
    tags: Vec<String>,
    note: String,
}

impl Order {
    /// Order number `number`; the source of the text and of the expected totals.
    fn numbered(number: u64) -> Self {
        let r = mix(number);
        let note_words = 2 + mix(r ^ 1) % 24;
        let mut note = String::new();
        for i in 0..note_words {
            note.push_str(WORDS[(mix(r ^ (i + 9)) % 8) as usize]);
            note.push(' ');
        }
        Self {
            user: skewed(r, USERS),
            item: mix(r ^ 2) % ITEMS,
            quantity: 1 + mix(r ^ 3) % 9,
            cents: 99 + mix(r ^ 4) % 100_000,
            tags: (0..mix(r ^ 5) % 4)
                .map(|i| TAGS[((r >> 7) + i) as usize % TAGS.len()].to_owned())
                .collect(),
            note,
        }
    }

    fn write_json(&self, out: &mut String) {
        let note = self.note.replace('"', "\\\"").replace('\n', "\\n");
        write!(
            out,
            r#"{{"user":{},"item":"item-{}","quantity":{},"cents":{},"tags":["#,
            self.user, self.item, self.quantity, self.cents
        )
        .unwrap();
        for (i, tag) in self.tags.iter().enumerate() {
            write!(out, "{}\"{tag}\"", if i == 0 { "" } else { "," }).unwrap();
        }
        writeln!(out, r#"],"paid":true,"note":"{note}"}}"#).unwrap();
    }

    fn from_json(line: &str) -> Option<Self> {
        let mut json = Json::parse(line)?;
        let Json::Bool(true) = json.take("paid")? else {
            return None;
        };
        let Json::List(tags) = json.take("tags")? else {
            return None;
        };
        Some(Self {
            user: json.take_number("user")?,
            item: json
                .take_text("item")?
                .strip_prefix("item-")?
                .parse()
                .ok()?,
            quantity: json.take_number("quantity")?,
            cents: json.take_number("cents")?,
            tags: tags
                .into_iter()
                .filter_map(|tag| match tag {
                    Json::Text(text) => Some(text),
                    _ => None,
                })
                .collect(),
            note: json.take_text("note")?,
        })
    }

    /// Sums of this over orders do not depend on the order of the orders.
    fn digest(&self) -> u64 {
        digest_item(self.user, self.item, self.quantity)
            .wrapping_add(digest_money(self.user, self.cents))
            .wrapping_add(checksum(self.note.as_bytes()))
            .wrapping_add(
                self.tags
                    .iter()
                    .map(|tag| checksum(tag.as_bytes()))
                    .fold(0, u64::wrapping_add),
            )
    }
}

fn digest_item(user: u64, item: u64, quantity: u64) -> u64 {
    mix(user << 32 | item).wrapping_mul(quantity)
}

fn digest_money(user: u64, cents: u64) -> u64 {
    mix(!user).wrapping_mul(cents)
}

/// The orders as text, in chunks of lines, and the digest they must give.
fn write_orders(threads: usize, chunks: usize) -> (Vec<String>, u64) {
    const ORDERS_PER_CHUNK: u64 = 1_000;
    let digest = AtomicU64::new(0);
    let next = AtomicUsize::new(0);
    let written = Mutex::new(Vec::with_capacity(chunks));
    run_threads(threads, |_| {
        while let Some(chunk) = claim(&next, chunks) {
            let first = chunk as u64 * ORDERS_PER_CHUNK;
            let mut text = String::new();
            for order in (first..first + ORDERS_PER_CHUNK).map(Order::numbered) {
                order.write_json(&mut text);
                digest.fetch_add(order.digest(), Ordering::Relaxed);
            }
            written.lock().unwrap().push(text);
        }
    });
    (written.into_inner().unwrap(), digest.into_inner())
}

// ---------------------------------------------------------------- threads

fn claim(next: &AtomicUsize, count: usize) -> Option<usize> {
    let index = next.fetch_add(1, Ordering::Relaxed);
    (index < count).then_some(index)
}

fn run_threads<T: Send>(threads: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    thread::scope(|scope| {
        let work = &work;
        let mut running = Vec::with_capacity(threads);
        for i in 0..threads {
            running.push(scope.spawn(move || work(i)));
        }
        running.into_iter().map(|t| t.join().unwrap()).collect()
    })
}

// -------------------------------------------------------------- analytics

#[derive(Default)]
struct Account {
    cents: u64,
    items: HashMap<String, u64>,
    tags: BTreeMap<String, u64>,
    notes: Vec<String>,
}

impl Account {
    fn add(&mut self, order: Order) {
        self.cents += order.cents;
        *self
            .items
            .entry(format!("item-{}", order.item))
            .or_default() += order.quantity;
        for tag in order.tags {
            *self.tags.entry(tag).or_default() += 1;
        }
        self.notes.push(order.note);
    }

    fn merge(&mut self, other: Self) {
        self.cents += other.cents;
        for (item, quantity) in other.items {
            *self.items.entry(item).or_default() += quantity;
        }
        for (tag, count) in other.tags {
            *self.tags.entry(tag).or_default() += count;
        }
        self.notes.extend(other.notes);
    }

    fn digest(&self, user: u64) -> u64 {
        let items = self.items.iter().map(|(item, &quantity)| {
            digest_item(user, item["item-".len()..].parse().unwrap(), quantity)
        });
        let tags = self
            .tags
            .iter()
            .map(|(tag, &count)| checksum(tag.as_bytes()).wrapping_mul(count));
        let notes = self.notes.iter().map(|note| checksum(note.as_bytes()));
        items
            .chain(tags)
            .chain(notes)
            .fold(digest_money(user, self.cents), u64::wrapping_add)
    }
}

type Accounts = HashMap<u64, Account>;

fn analytics(input: &[String], threads: usize) -> u64 {
    let next = AtomicUsize::new(0);
    let grouped = run_threads(threads, |_| {
        let mut parts: Vec<Accounts> = (0..threads).map(|_| Accounts::new()).collect();
        while let Some(chunk) = claim(&next, input.len()) {
            for line in input[chunk].lines() {
                let order = Order::from_json(line).expect("a valid order");
                let part = mix(order.user) as usize % threads;
                parts[part].entry(order.user).or_default().add(order);
            }
        }
        parts
    });
    let mut shuffled: Vec<Vec<Accounts>> = (0..threads).map(|_| Vec::new()).collect();
    for parts in grouped {
        for (to, part) in shuffled.iter_mut().zip(parts) {
            to.push(part);
        }
    }
    let shuffled: Vec<_> = shuffled
        .into_iter()
        .map(|parts| Mutex::new(Some(parts)))
        .collect();
    let reports = run_threads(threads, |i| {
        let parts = shuffled[i].lock().unwrap().take().unwrap();
        let mut merged = Accounts::new();
        for (user, account) in parts.into_iter().flatten() {
            merged.entry(user).or_default().merge(account);
        }
        let mut best: Vec<_> = merged.iter().map(|(user, a)| (a.cents, *user)).collect();
        best.sort_unstable_by(|a, b| b.cmp(a));
        let mut report = String::new();
        for (cents, user) in best.iter().take(20) {
            let items = merged[user].items.len();
            writeln!(
                report,
                "user {user}: {}.{:02} in {items} items",
                cents / 100,
                cents % 100
            )
            .unwrap();
        }
        black_box(&report);
        merged
            .iter()
            .map(|(user, account)| account.digest(*user))
            .fold(0, u64::wrapping_add)
    });
    reports.into_iter().fold(0, u64::wrapping_add)
}

// --------------------------------------------------------------- pipeline

struct Receipt {
    order: Order,
    text: String,
    text_checksum: u64,
}

fn pipeline(input: &[String], threads: usize) -> u64 {
    const BATCH: usize = 200;
    const QUEUE: usize = 8;
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let lanes: Vec<_> = (0..(threads / 3).max(1))
            .map(|_| {
                let (parsed, to_price) = sync_channel::<Vec<Order>>(QUEUE);
                let (priced, to_book) = sync_channel::<Vec<Receipt>>(QUEUE);
                let next = &next;
                scope.spawn(move || {
                    while let Some(chunk) = claim(next, input.len()) {
                        let mut lines = input[chunk].lines().peekable();
                        while lines.peek().is_some() {
                            let batch = lines.by_ref().take(BATCH);
                            let batch =
                                batch.map(|line| Order::from_json(line).expect("a valid order"));
                            parsed.send(batch.collect()).unwrap();
                        }
                    }
                });
                scope.spawn(move || {
                    for batch in to_price {
                        let receipts = batch.into_iter().map(|order| {
                            let tax = order.cents * 19 / 119;
                            let text = format!(
                                "user {}\n{} x item-{}\ntotal {} (tax {tax})\n{}\n{}",
                                order.user,
                                order.quantity,
                                order.item,
                                order.cents,
                                order.tags.join(", "),
                                order.note
                            );
                            let text_checksum = checksum(text.as_bytes());
                            Receipt {
                                order,
                                text,
                                text_checksum,
                            }
                        });
                        priced.send(receipts.collect()).unwrap();
                    }
                });
                scope.spawn(move || {
                    let mut digest = 0u64;
                    for receipt in to_book.into_iter().flatten() {
                        assert_eq!(checksum(receipt.text.as_bytes()), receipt.text_checksum);
                        digest = digest.wrapping_add(receipt.order.digest());
                    }
                    digest
                })
            })
            .collect();
        lanes
            .into_iter()
            .map(|lane| lane.join().unwrap())
            .fold(0, u64::wrapping_add)
    })
}

// --------------------------------------------------------------- sessions

/// A session's contents follow from its key and version.
struct Session {
    version: u64,
    fields: Vec<(String, String)>,
    body: Vec<u8>,
    checksum: u64,
}

impl Session {
    fn new(key: u64, version: u64) -> Self {
        let r = mix(key ^ version << 40);
        let fields = (0..3 + r % 6)
            .map(|i| {
                (
                    format!("field-{i}"),
                    format!("value {:x} of {key}", mix(r ^ i)),
                )
            })
            .collect();
        let words = 25 + (r >> 8) % 475;
        let body = (0..words)
            .flat_map(|i| (r.wrapping_add(i * i)).to_le_bytes())
            .collect();
        let mut session = Self {
            version,
            fields,
            body,
            checksum: 0,
        };
        session.checksum = session.compute_checksum();
        session
    }

    fn compute_checksum(&self) -> u64 {
        let fields = self
            .fields
            .iter()
            .map(|(_, value)| checksum(value.as_bytes()));
        fields.fold(checksum(&self.body) ^ self.version, u64::wrapping_add)
    }

    /// Reads the whole session, as sending it would.
    fn render(&self, key: u64) -> String {
        assert_eq!(
            self.compute_checksum(),
            self.checksum,
            "session {key} is damaged"
        );
        let mut out = format!(
            r#"{{"key":{key},"version":{},"size":{}"#,
            self.version,
            self.body.len()
        );
        for (name, value) in &self.fields {
            write!(out, r#","{name}":"{value}""#).unwrap();
        }
        out.push('}');
        out
    }
}

/// Request `number` for one of `keys` sessions: one in five replaces it.
fn request(number: u64, keys: u64) -> (bool, u64) {
    let r = mix(number ^ 0x5E55_1015);
    (r.is_multiple_of(5), skewed(mix(r), keys))
}

/// What the versions must add up to after requests `0..count`: every session
/// starts at version 1, and each replacement adds one.
fn expected_versions(threads: usize, count: u64, keys: u64) -> u64 {
    let sum_over = |n: u64, value: &(dyn Fn(u64) -> u64 + Sync)| {
        let threads = threads as u64;
        let sums = run_threads(threads as usize, |i| {
            (n * i as u64 / threads..n * (i as u64 + 1) / threads)
                .map(value)
                .fold(0, u64::wrapping_add)
        });
        sums.into_iter().fold(0, u64::wrapping_add)
    };
    sum_over(keys, &mix).wrapping_add(sum_over(count, &|number| match request(number, keys) {
        (true, key) => mix(key),
        (false, _) => 0,
    }))
}

/// Serves one request as a server would: from request text to response text.
fn serve(number: u64, keys: u64, replace: impl Fn(u64), read: impl Fn(u64) -> String) {
    let (is_put, key) = request(number, keys);
    let text = format!(
        r#"{{"op":"{}","key":{key}}}"#,
        if is_put { "put" } else { "get" }
    );
    let mut json = Json::parse(&text).expect("a valid request");
    let key = json.take_number("key").expect("a key");
    if json.take_text("op").as_deref() == Some("put") {
        replace(key);
    } else {
        black_box(read(key));
    }
}

/// Request latencies, in buckets a sixteenth of a power of two wide.
struct Latencies(Vec<u64>);

impl Latencies {
    fn record(&mut self, nanos: u64) {
        let nanos = nanos.max(16);
        let power = nanos.ilog2();
        let index = (power * 16) as usize + ((nanos >> (power - 4)) & 15) as usize;
        self.0[index.min(1023)] += 1;
    }

    fn percentile(all: &[Self], percent: f64) -> f64 {
        let total: u64 = all.iter().flat_map(|l| &l.0).sum();
        let mut left = (total as f64 * percent / 100.0) as u64;
        for index in 0..1024 {
            let count: u64 = all.iter().map(|l| l.0[index]).sum();
            if count > left {
                return (16 + index % 16) as f64 * 2f64.powi(index as i32 / 16 - 4) / 1000.0;
            }
            left -= count;
        }
        f64::NAN
    }
}

fn measure(requests: impl Iterator<Item = u64>, serve: impl Fn(u64)) -> Latencies {
    let mut latencies = Latencies(vec![0; 1024]);
    let mut before = Instant::now();
    for number in requests {
        serve(number);
        let after = Instant::now();
        latencies.record((after - before).as_nanos() as u64);
        before = after;
    }
    latencies
}

struct Served {
    versions: u64,
    expected: u64,
    millis: f64,
    latencies: Vec<Latencies>,
}

const SESSIONS_PER_THREAD: u64 = 16_000;

fn store(threads: usize, requests: u64) -> Served {
    const SHARDS: usize = 4096;
    let keys = SESSIONS_PER_THREAD * threads as u64;
    let shards: Vec<_> = (0..SHARDS).map(|_| RwLock::new(HashMap::new())).collect();
    let shard = |key: u64| &shards[(mix(key) >> 32) as usize % SHARDS];
    let next = AtomicUsize::new(0);
    run_threads(threads, |_| {
        while let Some(key) = claim(&next, keys as usize) {
            let key = key as u64;
            let session = Session::new(key, 1);
            shard(key).write().unwrap().insert(key, session);
        }
    });
    reset_peak();
    let total = requests * threads as u64;
    let start = Instant::now();
    let latencies = run_threads(threads, |i| {
        measure((i as u64..total).step_by(threads), |number| {
            serve(
                number,
                keys,
                |key| {
                    let mut sessions = shard(key).write().unwrap();
                    let session = sessions.get_mut(&key).expect("a session");
                    *session = Session::new(key, session.version + 1);
                },
                |key| shard(key).read().unwrap()[&key].render(key),
            );
        })
    });
    let millis = start.elapsed().as_secs_f64() * 1e3;
    let next = AtomicUsize::new(0);
    let versions = run_threads(threads, |_| {
        std::iter::from_fn(|| claim(&next, SHARDS))
            .map(|i| versions_in(&shards[i].read().unwrap()))
            .fold(0, u64::wrapping_add)
    });
    Served {
        versions: versions.into_iter().fold(0, u64::wrapping_add),
        expected: expected_versions(threads, total, keys),
        millis,
        latencies,
    }
}

fn versions_in(sessions: &HashMap<u64, Session>) -> u64 {
    sessions.iter().fold(0, |sum, (key, session)| {
        drop(session.render(*key));
        sum.wrapping_add(mix(*key).wrapping_mul(session.version))
    })
}

fn partitioned(threads: usize, requests: u64) -> Served {
    let keys = SESSIONS_PER_THREAD;
    let loaded = std::sync::Barrier::new(threads + 1);
    let (served, millis) = thread::scope(|scope| {
        let owners: Vec<_> = (0..threads)
            .map(|_| {
                let loaded = &loaded;
                scope.spawn(move || {
                    let sessions = (0..keys).map(|key| (key, Session::new(key, 1)));
                    let sessions = std::cell::RefCell::new(sessions.collect::<HashMap<_, _>>());
                    loaded.wait();
                    loaded.wait();
                    let latencies = measure(0..requests, |number| {
                        serve(
                            number,
                            keys,
                            |key| {
                                let mut sessions = sessions.borrow_mut();
                                let session = sessions.get_mut(&key).expect("a session");
                                *session = Session::new(key, session.version + 1);
                            },
                            |key| sessions.borrow()[&key].render(key),
                        );
                    });
                    loaded.wait();
                    (versions_in(&sessions.borrow()), latencies)
                })
            })
            .collect();
        loaded.wait();
        reset_peak();
        let start = Instant::now();
        loaded.wait();
        loaded.wait();
        let millis = start.elapsed().as_secs_f64() * 1e3;
        let served: Vec<_> = owners
            .into_iter()
            .map(|owner| owner.join().unwrap())
            .collect();
        (served, millis)
    });
    let (versions, latencies): (Vec<_>, Vec<_>) = served.into_iter().unzip();
    Served {
        versions: versions.into_iter().fold(0, u64::wrapping_add),
        expected: expected_versions(threads, requests, keys).wrapping_mul(threads as u64),
        millis,
        latencies,
    }
}

// ------------------------------------------------------------------- main

/// Linux: start counting the peak resident size anew.
fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn peak_mib() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kib = peak.and_then(|value| value.trim().strip_suffix(" kB")?.parse::<f64>().ok());
    kib.unwrap_or(f64::NAN) / 1024.0
}

fn main() -> ExitCode {
    // Damaged data ends the program at once: other threads may be waiting for
    // the one that found it.
    std::panic::set_hook(Box::new(|panic| {
        eprintln!("{panic}");
        std::process::exit(1);
    }));
    let mut args = std::env::args().skip(1);
    let job = args.next().unwrap_or_default();
    let threads = args.next().map_or_else(
        || thread::available_parallelism().map_or(4, usize::from),
        |threads| threads.parse().expect("THREADS is a number"),
    );
    let scale: f64 = args
        .next()
        .map_or(1.0, |scale| scale.parse().expect("SCALE is a number"));
    let scaled = |n: usize| ((n as f64 * scale) as usize).max(1);

    let (result, expected, millis) = match job.as_str() {
        "analytics" | "pipeline" => {
            let rounds = scaled(5);
            let (input, digest) = write_orders(threads, 32 * threads);
            reset_peak();
            let start = Instant::now();
            let results = (0..rounds).map(|_| match job.as_str() {
                "analytics" => analytics(&input, threads),
                _ => pipeline(&input, threads),
            });
            let wrong = results.filter(|&result| result != digest).count() as u64;
            (wrong, 0, start.elapsed().as_secs_f64() * 1e3)
        }
        "store" | "partitioned" => {
            let requests = scaled(400_000) as u64;
            let served = match job.as_str() {
                "store" => store(threads, requests),
                _ => partitioned(threads, requests),
            };
            print!(
                "p50_us={:.2} p99_us={:.2} p999_us={:.2} ",
                Latencies::percentile(&served.latencies, 50.0),
                Latencies::percentile(&served.latencies, 99.0),
                Latencies::percentile(&served.latencies, 99.9)
            );
            (served.versions, served.expected, served.millis)
        }
        _ => {
            eprintln!("usage: order_engine partitioned|analytics|store|pipeline [THREADS] [SCALE]");
            return ExitCode::from(2);
        }
    };
    let correct = result == expected;
    println!(
        "job={job} threads={threads} ms={millis:.1} peak_mb={:.1} correct={correct}",
        peak_mib()
    );
    if correct {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
