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

void nuvira_string_free(char *s);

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

#ifdef __cplusplus
}
#endif

#endif
