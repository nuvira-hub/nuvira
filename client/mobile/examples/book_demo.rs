//! Tries the address book requests of the phone on a computer, through the same C
//! function the app calls:
//!
//! ```text
//! NUVIRA_DATA_DIR=<folder> cargo run -p nuvira-mobile --example book_demo -- SERVER 'JSON' ['JSON'...]
//! ```
//!
//! Each JSON is one request ({"op": "login", "username": ..., "password": ...},
//! {"op": "books"}...); the server, the device name and the token of the last
//! sign-in (or of NUVIRA_ACCOUNT_TOKEN) are filled in. Each answer is printed on a
//! line of its own ("ok {...}" or "error ...").

use std::ffi::{CStr, CString, c_char};

use nuvira_mobile::{nuvira_book_request, nuvira_mobile_init, nuvira_string_free};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [server, requests @ ..] = args.as_slice() else {
        eprintln!("usage: book_demo SERVER 'JSON' ['JSON'...]");
        std::process::exit(2);
    };
    let dir = std::env::var("NUVIRA_DATA_DIR").expect("NUVIRA_DATA_DIR: a folder of its own");
    let c = |s: &str| CString::new(s).unwrap();
    // SAFETY: valid strings.
    unsafe { nuvira_mobile_init(c(&dir).as_ptr(), c(&format!("{dir}/book_demo.log")).as_ptr()) };
    let mut token = std::env::var("NUVIRA_ACCOUNT_TOKEN").unwrap_or_default();
    let mut failed = false;
    for request in requests {
        let mut value: serde_json::Value = serde_json::from_str(request).expect("a JSON object");
        value["server"] = server.as_str().into();
        value["device_name"] = "NuviraHub book_demo".into();
        if value.get("token").is_none() {
            value["token"] = token.as_str().into();
        }
        let mut error: *mut c_char = std::ptr::null_mut();
        // SAFETY: valid string and pointer; the results are freed below.
        let answer = unsafe { nuvira_book_request(c(&value.to_string()).as_ptr(), &mut error) };
        let take = |p: *mut c_char| {
            // SAFETY: made by the library, freed once.
            let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            unsafe { nuvira_string_free(p) };
            s
        };
        if answer.is_null() {
            failed = true;
            println!("error {}", if error.is_null() { String::new() } else { take(error) });
            continue;
        }
        let answer = take(answer);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&answer)
            && let Some(t) = v.get("token").and_then(|t| t.as_str())
        {
            token = t.to_string();
        }
        println!("ok {answer}");
    }
    std::process::exit(i32::from(failed));
}
