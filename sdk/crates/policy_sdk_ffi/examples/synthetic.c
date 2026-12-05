/* A synthetic client: connects with a grant, pushes random RGB8 frames at
 * 60 Hz on the server's video stream, prints each device state the
 * model's steps bring, and waits for the session to end.
 *
 *   synthetic <addr> <token> <cert_pem_file>
 *
 * Build (after `cargo build -p policy_sdk_ffi`):
 *   cc -std=c11 -I include examples/synthetic.c -L ../../target/debug -lpolicy_sdk_ffi -o synthetic
 */

/* nanosleep is POSIX, not C11. */
#define _POSIX_C_SOURCE 200809L

#include "policy_sdk.h"

#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#if defined(_WIN32)
#include <windows.h>
#elif defined(__APPLE__)
#include <mach/mach_time.h>
#endif

static atomic_bool closed;

/* Now, as the platform's monotonic clock reads it: the clock a host's
 * engine stamps its presents and audio positions on, and what every stamp
 * is. */
static int64_t now(void) {
#if defined(_WIN32)
    LARGE_INTEGER ticks;
    QueryPerformanceCounter(&ticks);
    return ticks.QuadPart;
#elif defined(__APPLE__)
    return (int64_t)mach_absolute_time();
#else
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + ts.tv_nsec;
#endif
}

static void on_closed(void *ctx, const char *reason) {
    (void)ctx;
    printf("session over: %s\n", reason);
    atomic_store(&closed, true);
}

/* Prints what a device holds and how far its axes have moved, and takes
 * it. A real host injects the edges from what it held before, and what
 * each count moved by since the last call. Usages are HID extended
 * usages: the page in the high 16 bits (0x07 keyboard, 0x09 button, 0x01
 * the mouse's axes), the id below. */
static int32_t apply(void *ctx, const uint32_t *buttons, size_t n_buttons,
                     const sdk_axis *axes, size_t n_axes) {
    printf("%s holds", (const char *)ctx);
    for (size_t i = 0; i < n_buttons; i++) {
        printf(" %#010x", buttons[i]);
    }
    for (size_t i = 0; i < n_axes; i++) {
        printf(", axis %#010x at %d", axes[i].usage, axes[i].count);
    }
    printf("\n");
    return SDK_OK;
}

static char *read_file(const char *path) {
    FILE *f = fopen(path, "rb");
    if (!f) {
        return NULL;
    }
    fseek(f, 0, SEEK_END);
    long n = ftell(f);
    fseek(f, 0, SEEK_SET);
    char *s = malloc((size_t)n + 1);
    if (!s || fread(s, 1, (size_t)n, f) != (size_t)n) {
        fclose(f);
        free(s);
        return NULL;
    }
    s[n] = '\0';
    fclose(f);
    return s;
}

/* xorshift: a new picture every frame, cheaply. */
static uint32_t noise_state = 0x9e3779b9u;
static void fill_noise(uint8_t *data, size_t len) {
    for (size_t i = 0; i < len; i++) {
        noise_state ^= noise_state << 13;
        noise_state ^= noise_state >> 17;
        noise_state ^= noise_state << 5;
        data[i] = (uint8_t)noise_state;
    }
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: %s <addr> <token> <cert_pem_file>\n", argv[0]);
        return 2;
    }
    char *cert_pem = read_file(argv[3]);
    if (!cert_pem) {
        fprintf(stderr, "cannot read %s\n", argv[3]);
        return 2;
    }

    sdk_target target = {.addr = argv[1], .token = argv[2], .cert_pem = cert_pem};
    char *error = NULL;
    sdk_connection *connection = sdk_connect(&target, &error);
    free(cert_pem);
    if (!connection) {
        fprintf(stderr, "connect failed: %s\n", error ? error : "?");
        sdk_string_free(error);
        return 1;
    }

    /* The table: the first video stream is the one fed. */
    size_t n = sdk_connection_stream_count(connection);
    sdk_stream video;
    int have_video = 0;
    for (size_t i = 0; i < n; i++) {
        sdk_stream stream;
        if (sdk_connection_stream(connection, i, &stream) != SDK_OK) {
            break;
        }
        printf("stream %zu: %s (%s", i, stream.name,
               stream.modality == SDK_MODALITY_VIDEO ? "video" : "audio");
        if (stream.modality == SDK_MODALITY_VIDEO) {
            printf(" %ux%u", stream.width, stream.height);
            if (!have_video) {
                video = stream;
                have_video = 1;
            }
        } else {
            printf(" %u ch", (unsigned)stream.channels);
        }
        printf(" at %u Hz)\n", stream.sample_rate);
    }
    if (!have_video) {
        fprintf(stderr, "the server declares no video stream\n");
        sdk_connection_free(connection);
        return 1;
    }

    sdk_video_source *source = NULL;
    if (sdk_set_video_source(connection, video.name, &source) != SDK_OK) {
        fprintf(stderr, "cannot bind %s\n", video.name);
        sdk_connection_free(connection);
        return 1;
    }
    /* A sink for every device the model has, each by its name. */
    size_t n_devices = sdk_connection_device_count(connection);
    for (size_t i = 0; i < n_devices; i++) {
        sdk_device device;
        if (sdk_connection_device(connection, i, &device) != SDK_OK) {
            break;
        }
        sdk_device_sink sink = {.ctx = (void *)device.name, .apply = apply, .destroy = NULL};
        if (sdk_set_device_sink(connection, device.name, sink) != SDK_OK) {
            fprintf(stderr, "cannot bind %s\n", device.name);
        }
    }
    /* Everything is bound: the start checks it, takes the connection and
     * runs the session's loops. */
    sdk_session *session = sdk_session_start(connection, &error);
    if (!session) {
        fprintf(stderr, "cannot start the session: %s\n", error ? error : "?");
        sdk_string_free(error);
        sdk_video_source_free(source);
        return 1;
    }
    sdk_session_on_closed(session, on_closed, NULL);

    /* Random frames at 60 Hz, each stamped as it is made; the session
     * samples whichever is newest at each of its ticks. */
    const uint32_t width = video.width, height = video.height;
    const size_t len = (size_t)width * height * 3;
    uint8_t *pixels = malloc(len);
    if (!pixels) {
        sdk_session_close(session, "out of memory");
    }
    const struct timespec period = {.tv_sec = 0, .tv_nsec = 1000000000L / 60};
    while (pixels && !atomic_load(&closed)) {
        fill_noise(pixels, len);
        sdk_video_frame frame = {
            .width = width, .height = height, .stride = width * 3,
            .data = pixels, .len = len, .at = now(),
        };
        int32_t rc = sdk_video_push(source, &frame);
        if (rc == SDK_CLOSED) {
            break;
        }
        if (rc != SDK_OK) {
            fprintf(stderr, "push refused (%d)\n", rc);
        }
        nanosleep(&period, NULL);
    }
    free(pixels);

    char *reason = NULL;
    sdk_session_join(session, &reason);
    printf("closed: %s\n", reason ? reason : "?");
    sdk_string_free(reason);
    sdk_video_source_free(source);
    sdk_session_free(session);
    return 0;
}
