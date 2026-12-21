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

#[derive(Default)]
struct Gathered {
    /// Instance name → its TXT strings (None: announced, TXT not seen yet).
    instances: HashMap<String, Option<Vec<String>>>,
}

fn with_browse(key: usize, f: impl FnOnce(&mut Gathered)) {
    if let Some(g) = BROWSES.lock().expect("browses").as_mut().and_then(|m| m.get_mut(&key)) {
        f(g)
    }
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
    if instance.is_null() {
        return;
    }
    if status == 0 {
        // SAFETY: a valid instance from dnsapi, freed below.
        let i = unsafe { &*instance };
        let name = unsafe { string(i.pszInstanceName) };
        let txt: Vec<String> = (0..i.dwPropertyCount as usize)
            .map(|n| unsafe { format!("{}={}", string(*i.keys.add(n)), string(*i.values.add(n))) })
            .collect();
        with_browse(ctx as usize, |g| {
            g.instances.insert(name, Some(txt));
        });
    }
    unsafe { DnsServiceFreeInstance(instance) };
}

pub(crate) async fn browse(wait: Duration) -> Result<Vec<Found>> {
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    BROWSES.lock().expect("browses").get_or_insert_with(HashMap::new).insert(key, Gathered::default());
    let result = browse_into(key, wait).await;
    let gathered = BROWSES.lock().expect("browses").as_mut().and_then(|m| m.remove(&key));
    result?;
    Ok(gathered
        .map(|g| g.instances.into_values().flatten().filter_map(|txt| Announcement::from_txt(&txt)).collect())
        .unwrap_or_default())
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
}

// Only dnsapi reads the requests; this side moves them and drops them after the
// cancel.
unsafe impl Send for Pending {}

fn start_browse(key: usize) -> Result<Pending> {
    let name: Box<[u16]> = wide(&full_type()).into_boxed_slice();
    let request = Box::new(DNS_SERVICE_BROWSE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: 0,
        QueryName: PCWSTR(name.as_ptr()),
        Anonymous: DNS_SERVICE_BROWSE_REQUEST_0 { pBrowseCallback: Some(browsed) },
        pQueryContext: key as *mut c_void,
    });
    let mut pending = Pending { cancel: Box::default(), _name: name, _browse: None, _resolve: None };
    // SAFETY: the request and its name live in `pending` until after the cancel;
    // the context is a number.
    let status = unsafe { DnsServiceBrowse(&*request, &mut *pending.cancel) };
    if status != DNS_REQUEST_PENDING {
        bail!("DnsServiceBrowse failed: {status}");
    }
    pending._browse = Some(request);
    Ok(pending)
}

fn start_resolve(key: usize, instance: &str) -> Option<Pending> {
    let mut name: Box<[u16]> = wide(instance).into_boxed_slice();
    let request = Box::new(DNS_SERVICE_RESOLVE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: 0,
        QueryName: PWSTR(name.as_mut_ptr()),
        pResolveCompletionCallback: Some(resolved),
        pQueryContext: key as *mut c_void,
    });
    let mut pending = Pending { cancel: Box::default(), _name: name, _browse: None, _resolve: None };
    // SAFETY: as for the browse.
    if unsafe { DnsServiceResolve(&*request, &mut *pending.cancel) } != DNS_REQUEST_PENDING {
        return None;
    }
    pending._resolve = Some(request);
    Some(pending)
}

async fn browse_into(key: usize, wait: Duration) -> Result<()> {
    let browse = start_browse(key)?;
    tokio::time::sleep(wait).await;
    // SAFETY: the handle of the browse started above.
    unsafe { DnsServiceBrowseCancel(&*browse.cancel) };
    // Callbacks still on their way find their browse gone or ignore the cancel.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(browse);

    // Instances announced without their TXT record in the same answer.
    let missing: Vec<String> = BROWSES
        .lock()
        .expect("browses")
        .as_ref()
        .and_then(|m| m.get(&key))
        .map(|g| g.instances.iter().filter(|(_, t)| t.is_none()).map(|(n, _)| n.clone()).collect())
        .unwrap_or_default();
    let cancels: Vec<Pending> = missing.iter().filter_map(|name| start_resolve(key, name)).collect();
    if !cancels.is_empty() {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        for cancel in &cancels {
            // SAFETY: handles of the resolves started above; one already completed
            // makes the cancel a no-op error.
            unsafe { DnsServiceResolveCancel(&*cancel.cancel) };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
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
