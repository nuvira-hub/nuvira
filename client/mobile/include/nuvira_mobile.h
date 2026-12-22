// NuviraHub mobile core (Rust, client/mobile): the C functions the iOS app and its
// screen broadcast extension call. Strings are UTF-8 and NUL-terminated; strings
// returned by the library are freed with nuvira_string_free.

#ifndef NUVIRA_MOBILE_H
#define NUVIRA_MOBILE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Events as JSON objects with a "type": "online" {id}, "offline" {reason},
// "connected" {viewer, direct}, "ended" {reason}, "keyframe", "chat" {text}, "locked".
// Called from the library's threads; must not call back into the library on the
// same thread (dispatch to a queue of your own).
typedef void (*nuvira_event_callback)(void *context, const char *json);

typedef struct NuviraShare NuviraShare;

// Data folder (the App Group container) and log file; once per process, first,
// before anything else of the library. 0, or -1 if the folder cannot be created.
int32_t nuvira_mobile_init(const char *data_dir, const char *log_file);

// A new temporary password, easy to dictate.
char *nuvira_mobile_random_password(void);

// The ID of the last registration, or NULL.
char *nuvira_mobile_cached_id(void);

// Registers without taking connections, to learn the ID (empty server: the public
// one). Blocks up to about 40 s: never on the main thread. NULL on failure, with
// *error set when error is not NULL.
char *nuvira_mobile_register(const char *server, const char *device_name, char **error);

// Whether server is written as a server address (empty: the public one): a host
// name, an IPv4 or IPv6 address ([...] before a port), an optional :port.
bool nuvira_mobile_server_valid(const char *server);

// Whether server (empty: the public one) answers, without registering anything.
// Blocks up to about 7 s: never on the main thread. NULL when it answers, else the
// reason as a message key ("@net.dns", "@net.refused", ...).
char *nuvira_mobile_check_server(const char *server);

void nuvira_string_free(char *s);

// A request to the address book of a NuviraHub Pro server, as JSON: {"server",
// "device_name", "token", "op", ...} with op "features", "login" {username, password,
// otp}, "account", "logout", "books", "put_entry" {entry}, "delete_entry" {id},
// "sso_begin", "sso_finish" {verifier} (client/mobile/src/book.rs). Blocks until the
// server answers (about 60 s at most): call it off the main thread, one at a time.
// Returns the answer as JSON, or NULL with *error set (a message key starting with
// '@', or a text) when error is not NULL.
char *nuvira_book_request(const char *request, char **error);

// Starts sharing the screen: registers and lets in one technician with password.
// Events go to callback(context, json) until nuvira_share_stop returns.
NuviraShare *nuvira_share_start(const char *server, const char *device_name, const char *password,
                                nuvira_event_callback callback, void *context);

// Whether a technician is watching: no need to encode otherwise.
bool nuvira_share_wants_frames(const NuviraShare *share);

// One frame from VideoToolbox: AVCC data (NAL units after big-endian lengths of
// length_size bytes) and, for keyframes, SPS and PPS without start codes (NULL, 0
// otherwise). capture_us: microseconds since 1970; encode_us: encoding time.
void nuvira_share_frame(const NuviraShare *share, const uint8_t *avcc, size_t avcc_len, uint32_t length_size,
                        const uint8_t *sps, size_t sps_len, const uint8_t *pps, size_t pps_len, bool keyframe,
                        uint32_t width, uint32_t height, uint64_t capture_us, uint32_t encode_us);

// A chat message to the technician.
void nuvira_share_chat(const NuviraShare *share, const char *message);

// Ends the session in progress; sharing goes on.
void nuvira_share_end_session(const NuviraShare *share);

// Stops sharing and frees share; no callback runs after it returns.
void nuvira_share_stop(NuviraShare *share);

// The viewer: this phone connects to a computer and controls it.
//
// Events as JSON objects with a "type": "connecting", "pending" {timeout_s},
// "code_required", "connected" {agent, os, direct, width, height, text,
// secure_attention}, "format" {width, height}, "displays" {displays: [{index, name,
// width, height, primary}], current}, "chat" {text}, "stats" {fps, kbps, rtt_ms,
// latency_ms}, and last "ended" {reason} (a message key starting with '@', a text,
// or empty when the phone ended it).
typedef struct NuviraView NuviraView;

// One H.264 frame: data in AVCC with 4-byte lengths; SPS and PPS when the frame
// brings them (NULL, 0 otherwise). The buffers live only during the call.
typedef void (*nuvira_frame_callback)(void *context, const uint8_t *data, size_t len, const uint8_t *sps,
                                      size_t sps_len, const uint8_t *pps, size_t pps_len, bool keyframe);

// Connects to target (an ID) through server (empty: the public one) with password.
// Events and frames go to the callbacks with context until nuvira_view_stop returns.
// account_token: the address book sign-in (NuviraHub Pro), empty or NULL without one.
// NULL when target is empty.
NuviraView *nuvira_view_start(const char *server, const char *device_name, const char *target,
                              const char *password, const char *account_token,
                              nuvira_event_callback callback, nuvira_frame_callback frames,
                              void *context);

// The pointer at x, y (0 to 1 across the picture).
void nuvira_view_mouse_move(const NuviraView *view, float x, float y);

// A mouse button (1 left, 2 right, 3 middle) pressed or released.
void nuvira_view_mouse_button(const NuviraView *view, int32_t button, bool down);

// The wheel, 120 per notch (positive dy: up; positive dx: right).
void nuvira_view_wheel(const NuviraView *view, int32_t dx, int32_t dy);

// A key by its W3C code ("KeyA", "Enter", "ControlLeft"...) pressed or released.
void nuvira_view_key(const NuviraView *view, const char *code, bool down);

// Characters typed as they are (when "connected" said text).
void nuvira_view_text(const NuviraView *view, const char *text);

// Ctrl+Alt+Del on the computer.
void nuvira_view_secure_attention(const NuviraView *view);

// A chat message to the person at the computer.
void nuvira_view_chat(const NuviraView *view, const char *message);

// Shows another screen of the computer.
void nuvira_view_select_display(const NuviraView *view, uint32_t index);

// Asks for a keyframe (the decoder lost track).
void nuvira_view_request_keyframe(const NuviraView *view);

// The two-factor code after "code_required"; empty or NULL: given up.
void nuvira_view_code(const NuviraView *view, const char *code);

// A command of the session menu as JSON (view.rs Command): {"cmd":"clipboard","text":...,
// "paste":true}, "quality", "resolution", "privacy", "audio", "restart_check", "restart",
// "list", "download", "upload". Answers come as events.
void nuvira_view_command(const NuviraView *view, const char *json);

// The computer's sound: 48 kHz interleaved stereo 16-bit samples (count values in all;
// the buffer lives only during the call), from any thread, until nuvira_view_stop
// returns. NULL callback: not played.
typedef void (*nuvira_audio_callback)(void *context, const int16_t *samples, size_t count);
void nuvira_view_set_audio(const NuviraView *view, nuvira_audio_callback callback, void *context);

// Ends the session and frees view; no callback runs after it returns.
void nuvira_view_stop(NuviraView *view);

#ifdef __cplusplus
}
#endif

#endif
