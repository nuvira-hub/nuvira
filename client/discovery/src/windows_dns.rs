//! DNS-SD through Windows' DNS Client service (dnsapi.dll, Windows 10 1903 or
//! later): the service already answers on port 5353 and has its own firewall
//! rule, so nothing here listens on the network.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use tracing::{debug, info};
use windows::Win32::Foundation::DNS_REQUEST_PENDING;
use windows::Win32::NetworkManagement::Dns::*;
use windows::core::{PCWSTR, PWSTR};

use crate::{Announcement, Found, SERVICE_TYPE};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// # Safety
/// `p` is null or a valid NUL-terminated wide string.
unsafe fn string(p: PWSTR) -> String {
    if p.is_null() { String::new() } else { unsafe { p.to_string().unwrap_or_default() } }
}

fn full_type() -> String {
    format!("{SERVICE_TYPE}.local")
}

/// A registration in the DNS Client service; deregistered on drop, or with
/// [`Registration::withdraw`], which waits for the service to confirm it.
///
/// Both completions come to [`completed`] with a number of [`OPS`] as context:
/// the registration's status and the name the service gave it (another one than
/// asked, "<ID>(1)", while a record of that name still exists), the
/// deregistration's status. A record the agent did not withdraw stays in the
/// service until the computer restarts (Lenovo W11, LAB W10, 2026-12-18: one
/// "<ID>(n)" with a dead port after every sign-in), so a leaving agent withdraws
/// and waits, and the name the service gave is withdrawn too.
pub(crate) struct Registration {
    /// Boxed: its address stays the same while the registration lives (the
    /// registration is moved around after the call).
    request: Box<DNS_SERVICE_REGISTER_REQUEST>,
    instance: *mut DNS_SERVICE_INSTANCE,
    /// The full name asked for (`<ID>._nuvira._udp.local`).
    name: String,
    host: String,
    /// The registration's number in [`OPS`].
    op: usize,
    withdrawn: bool,
}

// The request and the instance are only read by dnsapi, until `drop`.
unsafe impl Send for Registration {}
unsafe impl Sync for Registration {}

/// What the completion of a registration or a deregistration said.
#[derive(Clone, Debug, Default)]
struct Completion {
    status: Option<u32>,
    /// The instance's name in the completion (a registration's: the name given).
    name: Option<String>,
}

/// The completions, by the number given as context: one that arrives after
/// its waiter gave up finds nothing and does nothing.
static OPS: Mutex<Option<HashMap<usize, Completion>>> = Mutex::new(None);

fn new_op() -> usize {
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    OPS.lock().expect("ops").get_or_insert_with(HashMap::new).insert(key, Completion::default());
    key
}

fn op(key: usize) -> Option<Completion> {
    OPS.lock().expect("ops").as_ref().and_then(|m| m.get(&key).cloned())
}

fn end_op(key: usize) -> Option<Completion> {
    OPS.lock().expect("ops").as_mut().and_then(|m| m.remove(&key))
}

unsafe extern "system" fn completed(status: u32, ctx: *const c_void, instance: *const DNS_SERVICE_INSTANCE) {
    let name = match instance.is_null() {
        true => None,
        // SAFETY: a valid instance from dnsapi, freed below.
        false => Some(unsafe { string((*instance).pszInstanceName) }),
    };
    if !instance.is_null() {
        // The instance of the callback is a copy for the caller to free.
        unsafe { DnsServiceFreeInstance(instance) };
    }
    if let Some(c) = OPS.lock().expect("ops").as_mut().and_then(|m| m.get_mut(&(ctx as usize))) {
        c.status = Some(status);
        c.name = name;
    }
}

/// The instance of `name` on `host`, with `txt` (`key=value`).
fn construct(name: &str, host: &str, txt: &[String]) -> Result<*mut DNS_SERVICE_INSTANCE> {
    let name = wide(name);
    let host = wide(host);
    let (keys, values): (Vec<Vec<u16>>, Vec<Vec<u16>>) =
        txt.iter().filter_map(|s| s.split_once('=').map(|(k, v)| (wide(k), wide(v)))).unzip();
    let key_ptrs: Vec<PCWSTR> = keys.iter().map(|k| PCWSTR(k.as_ptr())).collect();
    let value_ptrs: Vec<PCWSTR> = values.iter().map(|v| PCWSTR(v.as_ptr())).collect();
    // SAFETY: every pointer is to a NUL-terminated string alive for the call; the
    // function copies them into the instance it returns.
    let instance = unsafe {
        DnsServiceConstructInstance(
            PCWSTR(name.as_ptr()),
            PCWSTR(host.as_ptr()),
            None,
            None,
            // Not a port anyone connects to: the direct connection's is in the TXT
            // record, otherwise the connection goes through the server.
            21116,
            0,
            0,
            key_ptrs.len() as u32,
            key_ptrs.as_ptr(),
            value_ptrs.as_ptr(),
        )
    };
    if instance.is_null() {
        bail!("DnsServiceConstructInstance failed");
    }
    Ok(instance)
}

fn request(instance: *mut DNS_SERVICE_INSTANCE, op: usize) -> Box<DNS_SERVICE_REGISTER_REQUEST> {
    Box::new(DNS_SERVICE_REGISTER_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: 0,
        pServiceInstance: instance,
        pRegisterCompletionCallback: Some(completed),
        pQueryContext: op as *mut c_void,
        hCredentials: Default::default(),
        unicastEnabled: false.into(),
    })
}

fn host() -> String {
    format!("{}.local", std::env::var("COMPUTERNAME").unwrap_or_else(|_| "nuvira".into()))
}

pub(crate) fn register(a: &Announcement) -> Result<Registration> {
    let name = format!("{}.{}", a.instance(), full_type());
    let host = host();
    let instance = construct(&name, &host, &a.txt())?;
    let op = new_op();
    let request = request(instance, op);
    // SAFETY: the request and its instance are valid and stay so until drop; the
    // context is a number.
    let status = unsafe { DnsServiceRegister(&*request, None) };
    if status != DNS_REQUEST_PENDING as u32 {
        end_op(op);
        // SAFETY: made above, not used by dnsapi after a failed call.
        unsafe { DnsServiceFreeInstance(instance) };
        bail!("DnsServiceRegister failed: {status}");
    }
    Ok(Registration { request, instance, name, host, op, withdrawn: false })
}

/// Starts the deregistration of `request` with a new context; its number.
fn deregister(request: &mut DNS_SERVICE_REGISTER_REQUEST) -> Option<usize> {
    let op = new_op();
    request.pQueryContext = op as *mut c_void;
    // SAFETY: a valid request (the one that registered, or one made for its name).
    let status = unsafe { DnsServiceDeRegister(&*request, None) };
    if status != DNS_REQUEST_PENDING as u32 {
        debug!(status, "DnsServiceDeRegister");
        end_op(op);
        return None;
    }
    Some(op)
}

/// Deregisters the instance `name` (full name) made anew: the service keeps its
/// records by name, so this also withdraws one that an agent before left
/// behind. Its number, to wait for.
fn deregister_name(name: &str, host: &str) -> Option<usize> {
    let instance = construct(name, host, &[]).ok()?;
    let mut request = request(instance, 0);
    let op = deregister(&mut request);
    // SAFETY: dnsapi copied what it needed during the call (as for the instance
    // of a registration's own deregistration).
    unsafe { DnsServiceFreeInstance(instance) };
    op
}

/// Waits up to `wait` for the completions `ops`; what each said (`None`: none yet).
async fn wait_for(ops: &[usize], wait: Duration) -> Vec<Option<u32>> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let statuses: Vec<Option<u32>> = ops.iter().map(|k| op(*k).and_then(|c| c.status)).collect();
        if statuses.iter().all(Option::is_some) || tokio::time::Instant::now() >= deadline {
            for k in ops {
                end_op(*k);
            }
            return statuses;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Registration {
    /// What the service said of the registration: `None` while it has not, else
    /// its status (0: announced).
    pub(crate) fn status(&self) -> Option<u32> {
        op(self.op).and_then(|c| c.status)
    }

    /// The name the service gave, when it is another one than asked.
    fn renamed(&self) -> Option<String> {
        op(self.op).and_then(|c| c.name).filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(&self.name))
    }

    /// Withdraws the announcement and waits up to `wait` for the service to
    /// confirm it (also for the name it gave, if another one).
    pub(crate) async fn withdraw(mut self, wait: Duration) {
        self.withdrawn = true;
        let renamed = self.renamed();
        let mut ops = Vec::new();
        ops.extend(deregister(&mut self.request));
        if let Some(name) = &renamed {
            ops.extend(deregister_name(name, &self.host));
        }
        let statuses = wait_for(&ops, wait).await;
        if statuses.iter().any(|s| *s != Some(0)) || renamed.is_some() {
            info!(?statuses, renamed, "announcement on the local network withdrawn");
        } else {
            debug!("announcement on the local network withdrawn");
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.withdrawn {
            let renamed = self.renamed();
            if let Some(op) = deregister(&mut self.request) {
                // Nobody waits for it.
                end_op(op);
            }
            if let Some(op) = renamed.and_then(|name| deregister_name(&name, &self.host)) {
                end_op(op);
            }
        }
        end_op(self.op);
        // SAFETY: dnsapi copied what it needed during the calls.
        unsafe { DnsServiceFreeInstance(self.instance) };
    }
}

/// Withdraws records of `id` that agents before this one left in the service
/// (the plain name and the names it gives on a clash, "<ID>(1)" to "<ID>(9)"),
/// waiting up to `wait`. Called before the first announcement of an agent, when
/// no other agent of this computer announces any more. The names withdrawn.
pub(crate) async fn withdraw_leftovers(id: &str, wait: Duration) -> Vec<String> {
    let host = host();
    let names: Vec<String> = std::iter::once(String::new())
        .chain((1..=9).map(|n| format!("({n})")))
        .map(|suffix| format!("{id}{suffix}.{}", full_type()))
        .collect();
    let mut ops = Vec::new();
    let mut asked = Vec::new();
    for name in &names {
        if let Some(op) = deregister_name(name, &host) {
            ops.push(op);
            asked.push(name.clone());
        }
    }
    let statuses = wait_for(&ops, wait).await;
    asked.into_iter().zip(statuses).filter(|(_, s)| *s == Some(0)).map(|(n, _)| n).collect()
}

/// What a browse has gathered, by its number (the callbacks' context): a callback
/// that arrives after its browse ended finds nothing and does nothing.
static BROWSES: Mutex<Option<HashMap<usize, Gathered>>> = Mutex::new(None);
static NEXT: AtomicUsize = AtomicUsize::new(1);

/// The resolves under way, by their number (their callback's context): the
/// browse they belong to and the instance asked for.
static RESOLVES: Mutex<Option<HashMap<usize, (usize, String)>>> = Mutex::new(None);

/// How long the instances of a browse are given to answer their resolve.
///
/// The DNS Client service gives a registration's PTR and TXT records a TTL of
/// 4500 s and its SRV record one of 120 s (RFC 6762 section 10), with no way to
/// change them (`DNS_SERVICE_INSTANCE` has no TTL). An agent that leaves without
/// a goodbye (killed on some Windows builds, a computer cut off the network)
/// stays in the other computers' caches by its PTR and TXT records, up to 75 min
/// or until the cache gives up on it after unanswered queries; a resolve needs
/// its SRV record, gone from the caches 120 s after the agent last answered, and
/// then nobody answers. A live agent answers at once (from the cache: a few ms;
/// on the network: about 1 s, NUC 2026-12-21).
const RESOLVE_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Gathered {
    /// Instance name: its TXT strings (None: announced, TXT not seen yet).
    instances: HashMap<String, Option<Vec<String>>>,
    /// Instances whose resolve answered (lower case), with their TXT strings.
    answered: HashMap<String, Vec<String>>,
    /// Instances whose resolve finished without an answer (lower case).
    failed: Vec<String>,
}

impl Gathered {
    /// The TXT strings of the instances that answered their resolve, and the
    /// names of those that did not: records left behind ([`RESOLVE_WAIT`]).
    /// Instances whose resolve could not be asked (not in `asked`) are kept as
    /// browsed.
    fn verified(self, asked: &[String]) -> (Vec<Vec<String>>, Vec<String>) {
        let asked: std::collections::HashSet<String> = asked.iter().map(|n| n.to_lowercase()).collect();
        let mut kept = Vec::new();
        let mut stale = Vec::new();
        for (name, txt) in self.instances {
            let low = name.to_lowercase();
            match self.answered.get(&low) {
                Some(fresh) if !fresh.is_empty() => kept.push(fresh.clone()),
                Some(_) => kept.extend(txt),
                None if !asked.contains(&low) => kept.extend(txt),
                None => stale.push(name),
            }
        }
        (kept, stale)
    }

    /// Every resolve asked has finished.
    fn all_resolved(&self, asked: &[String]) -> bool {
        asked.iter().all(|n| {
            let low = n.to_lowercase();
            self.answered.contains_key(&low) || self.failed.contains(&low)
        })
    }
}

fn with_browse<T>(key: usize, f: impl FnOnce(&mut Gathered) -> T) -> Option<T> {
    BROWSES.lock().expect("browses").as_mut().and_then(|m| m.get_mut(&key)).map(f)
}

unsafe extern "system" fn browsed(status: u32, ctx: *const c_void, records: *const DNS_RECORDW) {
    let key = ctx as usize;
    let mut r = records;
    while status == 0 && !r.is_null() {
        // SAFETY: a record list from dnsapi, freed below.
        let rec = unsafe { &*r };
        let gone = rec.dwTtl == 0;
        if rec.wType == DNS_TYPE_PTR.0 {
            let instance = unsafe { string(rec.Data.PTR.pNameHost) };
            with_browse(key, |g| {
                if gone {
                    g.instances.remove(&instance);
                } else {
                    g.instances.entry(instance).or_default();
                }
            });
        } else if rec.wType == DNS_TYPE_TEXT.0 {
            let instance = unsafe { string(rec.pName) };
            // SAFETY: a TXT record's data holds dwStringCount strings (the array is
            // declared with one element and continues past it).
            let txt = unsafe {
                let data = &rec.Data.TXT;
                let first = data.pStringArray.as_ptr();
                (0..data.dwStringCount as usize).map(|i| string(*first.add(i))).collect::<Vec<_>>()
            };
            with_browse(key, |g| {
                if gone {
                    g.instances.remove(&instance);
                } else {
                    g.instances.insert(instance, Some(txt));
                }
            });
        }
        r = rec.pNext;
    }
    if !records.is_null() {
        // SAFETY: the list given to the callback is the callee's to free.
        unsafe { DnsFree(Some(records as *const c_void), DnsFreeRecordList) };
    }
}

unsafe extern "system" fn resolved(status: u32, ctx: *const c_void, instance: *const DNS_SERVICE_INSTANCE) {
    let asked = RESOLVES.lock().expect("resolves").as_ref().and_then(|m| m.get(&(ctx as usize)).cloned());
    let txt = match (status, instance.is_null()) {
        (0, false) => {
            // SAFETY: a valid instance from dnsapi, freed below.
            let i = unsafe { &*instance };
            Some(
                (0..i.dwPropertyCount as usize)
                    .map(|n| unsafe { format!("{}={}", string(*i.keys.add(n)), string(*i.values.add(n))) })
                    .collect::<Vec<String>>(),
            )
        }
        _ => None,
    };
    if !instance.is_null() {
        // SAFETY: the instance of the callback is a copy for the caller to free.
        unsafe { DnsServiceFreeInstance(instance) };
    }
    if let Some((key, name)) = asked {
        let name = name.to_lowercase();
        with_browse(key, |g| match txt {
            Some(txt) => {
                g.answered.insert(name, txt);
            }
            None => g.failed.push(name),
        });
    }
}

pub(crate) async fn browse(wait: Duration) -> Result<Vec<Found>> {
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    BROWSES.lock().expect("browses").get_or_insert_with(HashMap::new).insert(key, Gathered::default());
    let result = browse_into(key, wait).await;
    let gathered = BROWSES.lock().expect("browses").as_mut().and_then(|m| m.remove(&key));
    let asked = result?;
    let (kept, stale) = gathered.map(|g| g.verified(&asked)).unwrap_or_default();
    if !stale.is_empty() {
        debug!(?stale, "announced but not answering: left out");
    }
    Ok(kept.iter().filter_map(|txt| Announcement::from_txt(txt)).collect())
}

/// A browse or resolve under way: its handle, and the request with the strings it
/// points to, which dnsapi keeps using until the request is cancelled (freed
/// earlier, every browse crashed). The handle is boxed too: dnsapi writes to it
/// after the call that filled it (moved with the rest, every browse of a debug
/// build crashed in `DnsServiceBrowseCancel`, a jump to address 0; NUC
/// 2026-12-21).
struct Pending {
    cancel: Box<DNS_SERVICE_CANCEL>,
    _name: Box<[u16]>,
    _browse: Option<Box<DNS_SERVICE_BROWSE_REQUEST>>,
    _resolve: Option<Box<DNS_SERVICE_RESOLVE_REQUEST>>,
    /// A resolve's number in [`RESOLVES`].
    resolve_op: Option<usize>,
}

// Only dnsapi reads the requests; this side moves them and drops them after the
// cancel.
unsafe impl Send for Pending {}

impl Pending {
    fn new(name: Box<[u16]>) -> Self {
        Pending { cancel: Box::default(), _name: name, _browse: None, _resolve: None, resolve_op: None }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(op) = self.resolve_op
            && let Some(m) = RESOLVES.lock().expect("resolves").as_mut()
        {
            m.remove(&op);
        }
    }
}

fn start_browse(key: usize) -> Result<Pending> {
    let name: Box<[u16]> = wide(&full_type()).into_boxed_slice();
    let request = Box::new(DNS_SERVICE_BROWSE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: 0,
        QueryName: PCWSTR(name.as_ptr()),
        Anonymous: DNS_SERVICE_BROWSE_REQUEST_0 { pBrowseCallback: Some(browsed) },
        pQueryContext: key as *mut c_void,
    });
    let mut pending = Pending::new(name);
    // SAFETY: the request, its name and the handle live in `pending` until after
    // the cancel; the context is a number.
    let status = unsafe { DnsServiceBrowse(&*request, &mut *pending.cancel) };
    if status != DNS_REQUEST_PENDING {
        bail!("DnsServiceBrowse failed: {status}");
    }
    pending._browse = Some(request);
    Ok(pending)
}

fn start_resolve(key: usize, instance: &str) -> Option<Pending> {
    let op = NEXT.fetch_add(1, Ordering::Relaxed);
    RESOLVES
        .lock()
        .expect("resolves")
        .get_or_insert_with(HashMap::new)
        .insert(op, (key, instance.to_string()));
    let mut name: Box<[u16]> = wide(instance).into_boxed_slice();
    let request = Box::new(DNS_SERVICE_RESOLVE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: 0,
        QueryName: PWSTR(name.as_mut_ptr()),
        pResolveCompletionCallback: Some(resolved),
        pQueryContext: op as *mut c_void,
    });
    let mut pending = Pending::new(name);
    // Dropped (its number taken out of RESOLVES) when the resolve fails to start.
    pending.resolve_op = Some(op);
    // SAFETY: as for the browse.
    if unsafe { DnsServiceResolve(&*request, &mut *pending.cancel) } != DNS_REQUEST_PENDING {
        return None;
    }
    pending._resolve = Some(request);
    Some(pending)
}

/// Browses for `wait`, then resolves every instance found, which also tells the
/// live ones from records left behind ([`RESOLVE_WAIT`]). The instances whose
/// resolve was asked.
async fn browse_into(key: usize, wait: Duration) -> Result<Vec<String>> {
    let browse = start_browse(key)?;
    tokio::time::sleep(wait).await;
    // SAFETY: the handle of the browse started above.
    unsafe { DnsServiceBrowseCancel(&*browse.cancel) };
    // Callbacks still on their way find their browse gone or ignore the cancel.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(browse);

    let names: Vec<String> = with_browse(key, |g| g.instances.keys().cloned().collect()).unwrap_or_default();
    let mut asked = Vec::new();
    let mut resolves = Vec::new();
    for name in names {
        if let Some(p) = start_resolve(key, &name) {
            asked.push(name);
            resolves.push(p);
        }
    }
    if !resolves.is_empty() {
        let deadline = tokio::time::Instant::now() + RESOLVE_WAIT;
        while tokio::time::Instant::now() < deadline
            && !with_browse(key, |g| g.all_resolved(&asked)).unwrap_or(true)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for p in &resolves {
            // SAFETY: handles of the resolves started above; one already completed
            // makes the cancel a no-op error.
            unsafe { DnsServiceResolveCancel(&*p.cancel) };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(asked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txt(id: &str, port: u16) -> Vec<String> {
        vec![format!("id={id}"), format!("p={port}")]
    }

    #[test]
    fn only_instances_that_answer_are_kept() {
        let mut g = Gathered::default();
        g.instances.insert("111111111._nuvira._udp.local".into(), Some(txt("111111111", 1)));
        g.instances.insert("222222222._nuvira._udp.local".into(), Some(txt("222222222", 2)));
        // Announced without TXT in the browse: its TXT from the resolve.
        g.instances.insert("333333333._nuvira._udp.local".into(), None);
        // Its resolve could not be asked: kept as browsed.
        g.instances.insert("444444444._nuvira._udp.local".into(), Some(txt("444444444", 4)));
        // A fresher TXT from the resolve.
        g.answered.insert("111111111._nuvira._udp.local".into(), txt("111111111", 11));
        g.answered.insert("333333333._nuvira._udp.local".into(), txt("333333333", 3));
        g.failed.push("222222222._nuvira._udp.local".into());
        // The case of the names may differ.
        let asked: Vec<String> = ["111111111", "222222222", "333333333"]
            .iter()
            .map(|id| format!("{id}._NUVIRA._udp.local"))
            .collect();
        assert!(g.all_resolved(&asked));
        let (mut kept, stale) = g.verified(&asked);
        kept.sort();
        assert_eq!(kept, vec![txt("111111111", 11), txt("333333333", 3), txt("444444444", 4)]);
        assert_eq!(stale, vec!["222222222._nuvira._udp.local".to_string()]);
    }

    #[test]
    fn an_instance_that_does_not_answer_in_time_is_stale() {
        let mut g = Gathered::default();
        g.instances.insert("555555555._nuvira._udp.local".into(), Some(txt("555555555", 5)));
        g.instances.insert("666666666._nuvira._udp.local".into(), None);
        let asked =
            vec!["555555555._nuvira._udp.local".to_string(), "666666666._nuvira._udp.local".to_string()];
        assert!(!g.all_resolved(&asked));
        let (kept, mut stale) = g.verified(&asked);
        stale.sort();
        assert!(kept.is_empty());
        assert_eq!(stale, asked);
    }

    #[test]
    fn an_answer_without_txt_keeps_the_browsed_one() {
        let mut g = Gathered::default();
        g.instances.insert("777777777._nuvira._udp.local".into(), Some(txt("777777777", 7)));
        g.answered.insert("777777777._nuvira._udp.local".into(), Vec::new());
        let (kept, stale) = g.verified(&["777777777._nuvira._udp.local".to_string()]);
        assert_eq!(kept, vec![txt("777777777", 7)]);
        assert!(stale.is_empty());
    }
}

/// Live, with the DNS Client service: `cargo test -p nuvira-discovery -- --ignored`.
#[cfg(test)]
mod live {
    use super::*;

    /// A debug build of a browse crashed in `DnsServiceBrowseCancel` while the
    /// cancel handles were moved after the call that filled them.
    #[tokio::test]
    #[ignore = "needs the DNS Client service and a network"]
    async fn browse_and_resolve_do_not_crash() {
        for _ in 0..3 {
            browse(Duration::from_millis(500)).await.expect("browse");
        }
    }
}
