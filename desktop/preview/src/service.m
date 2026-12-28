// The App Sandbox entitlement is applied by macOS at XPC service launch.
// Do not accept input before checking that entitlement and limiting resources.
#include <Security/SecTask.h>
#include <dispatch/dispatch.h>
#include <signal.h>
#include <time.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>
#include <xpc/xpc.h>

static bool sandboxed(void) {
    SecTaskRef task = SecTaskCreateFromSelf(NULL);
    if (!task) return false;
    CFTypeRef value = SecTaskCopyValueForEntitlement(
        task, CFSTR("com.apple.security.app-sandbox"), NULL);
    CFRelease(task);
    const bool enabled = value == kCFBooleanTrue;
    if (value) CFRelease(value);
    return enabled;
}

static bool limit(int resource, rlim_t maximum) {
    struct rlimit values;
    if (getrlimit(resource, &values) != 0) return false;
    if (values.rlim_cur > maximum) values.rlim_cur = maximum;
    values.rlim_max = values.rlim_cur;
    return setrlimit(resource, &values) == 0;
}

// Requests share a process and run serially. Limit CPU time relative to
// the start of this request, without spending another request's budget.
static bool cpu_budget(rlim_t seconds) {
    struct rlimit max;
    struct timespec used;
    if (getrlimit(RLIMIT_CPU, &max) ||
        clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &used)) return false;
    rlim_t deadline = (rlim_t)used.tv_sec + seconds;
    max.rlim_cur = deadline < max.rlim_max ? deadline : max.rlim_max;
    return setrlimit(RLIMIT_CPU, &max) == 0;
}

static dispatch_queue_t requests;
static dispatch_semaphore_t slots;
static rlim_t cpu_seconds;
static void (*decode)(int);

// Exit unless the current work ends within six seconds.
void damson_preview_busy(bool working) {
    alarm(working ? 6 : 0);
}

static void accept_client(xpc_connection_t peer) {
    // XPC serializes events on one connection. Accept exactly one channel.
    __block bool used = false;
    xpc_connection_set_event_handler(peer, ^(xpc_object_t event) {
        if (used || xpc_get_type(event) != XPC_TYPE_DICTIONARY) {
            xpc_connection_cancel(peer);
            return;
        }
        xpc_object_t reply = xpc_dictionary_create_reply(event);
        if (!reply || dispatch_semaphore_wait(slots, DISPATCH_TIME_NOW) != 0) {
            xpc_connection_cancel(peer);
            return;
        }
        used = true;
        int channel = xpc_dictionary_dup_fd(event, "channel");
        if (channel < 0) {
            dispatch_semaphore_signal(slots);
            xpc_connection_cancel(peer);
            return;
        }
        // Accept before queueing. The client bounds acceptance and decoding
        // separately, so another picture must not delay this reply.
        xpc_dictionary_set_bool(reply, "ready", true);
        // Sending the reply ends XPC's transaction for the message.
        xpc_transaction_begin();
        xpc_connection_send_message(peer, reply);
        dispatch_async(requests, ^{
            if (!cpu_budget(cpu_seconds)) _exit(EXIT_FAILURE);
            // Account for native allocations in addition to the Rust heap bound.
            dispatch_source_t memory = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER,
                0, 0, dispatch_get_global_queue(QOS_CLASS_UTILITY, 0));
            if (!memory) _exit(EXIT_FAILURE);
            dispatch_source_set_timer(memory, DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC, 0);
            dispatch_source_set_event_handler(memory, ^{
                struct rusage usage;
                if (getrusage(RUSAGE_SELF, &usage) || usage.ru_maxrss > 384L * 1024 * 1024)
                    _exit(EXIT_FAILURE);
            });
            dispatch_activate(memory);
            damson_preview_busy(true);
            decode(channel);
            damson_preview_busy(false);
            dispatch_source_cancel(memory);
            xpc_connection_cancel(peer);
            dispatch_semaphore_signal(slots);
            xpc_transaction_end();
        });
    });
    xpc_connection_activate(peer);
}

// The same program serves several bundles. Each one is a process with its own
// queue and limits.
bool damson_preview_named(const char *wanted) {
    CFStringRef name = CFBundleGetIdentifier(CFBundleGetMainBundle());
    char text[64];
    return name && CFStringGetCString(name, text, sizeof text, kCFStringEncodingUTF8)
        && strcmp(text, wanted) == 0;
}

_Noreturn void damson_preview_service(void (*run)(int), uint32_t seconds, uint32_t requests_at_once) {
    if (!sandboxed() || !limit(RLIMIT_CORE, 0) || !limit(RLIMIT_FSIZE, 0) ||
        !limit(RLIMIT_NPROC, 0))
        _exit(EXIT_FAILURE);
    signal(SIGALRM, SIG_DFL);
    requests = dispatch_queue_create("org.damson.PictureDecoder", DISPATCH_QUEUE_SERIAL);
    slots = dispatch_semaphore_create(requests_at_once);
    cpu_seconds = seconds;
    if (!requests || !slots) _exit(EXIT_FAILURE);
    decode = run;
    xpc_main(accept_client);
}
