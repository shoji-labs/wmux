/* wmuxcore: wmux's commands behind a C ABI (docs/in-process.md).
 * Kept by hand beside src/lib.rs, which documents each export. */
#ifndef WMUXCORE_H
#define WMUXCORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define WMUX_ABI_VERSION 1

enum {
    WMUX_DONE = 0,
    WMUX_FAILED = 1,
    WMUX_UNSUPPORTED = 2,
    WMUX_CANCELLED = 3,
    WMUX_PANICKED = 4,
};

/* UTF-8 and its length in bytes, not terminated; ptr may be NULL when len is 0. */
typedef struct WmuxString {
    const uint8_t* ptr;
    size_t len;
} WmuxString;

/* An empty string is not given. */
typedef struct WmuxContext {
    WmuxString socket;     /* the server (-L); empty: the build's default */
    WmuxString session;    /* the session a command with no target acts on */
    int64_t pane;          /* the pane the command runs in; negative: none */
    WmuxString directory;  /* where new programs start; empty: the current directory */
    WmuxString program;    /* the wmux executable; empty: wmux on the PATH */
} WmuxContext;

/* Strings passed to a callback are valid only during the call; a NULL
 * callback drops what it would receive. */
typedef struct WmuxSink {
    void (*text)(void* state, WmuxString text);
    void (*row)(void* state, WmuxString line, const WmuxString* names,
                const WmuxString* values, size_t count);
    void (*error)(void* state, WmuxString message);
} WmuxSink;

/* How an attachment ended. */
enum {
    WMUX_DETACHED = 0,
    WMUX_EXITED = 1,   /* the session's program exited with code */
    WMUX_REFUSED = 2,  /* it could not attach; message says why */
};

/* Called on a thread of the attachment's until wmux_attach_detach returns;
 * the bytes are valid only during the call. */
typedef struct WmuxAttachSink {
    void (*output)(void* state, const uint8_t* bytes, size_t len);
    void (*ended)(void* state, int32_t how, int32_t code, WmuxString message);
} WmuxAttachSink;

typedef struct WmuxCall WmuxCall;
typedef struct WmuxAttach WmuxAttach;

uint32_t    wmux_abi_version(void);
const char* wmux_version(void);
uint32_t    wmux_protocol_version(void);
WmuxCall*   wmux_call_new(void);
void        wmux_call_cancel(const WmuxCall* call); /* from any thread */
void        wmux_call_free(WmuxCall* call);
int32_t     wmux_execute(const WmuxCall* call, const WmuxContext* context,
                         const WmuxString* words, size_t count,
                         const WmuxSink* sink, void* state);

/* NULL when it cannot attach, after ended has said why. */
WmuxAttach* wmux_attach_open(const WmuxContext* context, WmuxString target,
                             uint16_t cols, uint16_t rows,
                             const WmuxAttachSink* sink, void* state);
int32_t     wmux_attach_input(const WmuxAttach* attach, const uint8_t* bytes, size_t len);
int32_t     wmux_attach_resize(const WmuxAttach* attach, uint16_t cols, uint16_t rows);
/* Detaches and frees; returns once no callback will come, so never from one. */
void        wmux_attach_detach(WmuxAttach* attach);

#ifdef __cplusplus
}
#endif

#endif
