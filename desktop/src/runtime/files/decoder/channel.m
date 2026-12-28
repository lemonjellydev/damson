// The service receives one end of a connected local socket. The socket carries
// bounded bytes directly so an image never enters an XPC dictionary.
#include <dispatch/dispatch.h>
#include <xpc/xpc.h>
#import <Foundation/Foundation.h>

bool damson_preview_supported(void) {
    if (__builtin_available(macOS 14.4, *)) return true;
    return false;
}

bool damson_clips_supported(void) {
    if (!damson_preview_supported()) return false;
    @autoreleasepool {
        NSURL *root = [NSBundle.mainBundle.bundleURL URLByAppendingPathComponent:@"Contents/XPCServices"];
        for (NSString *name in @[@"org.damson.ClipPreview.xpc", @"org.damson.ClipPlayer.xpc"]) {
            NSURL *url = [root URLByAppendingPathComponent:name];
            if (![NSBundle bundleWithURL:url].executableURL) return false;
        }
        return true;
    }
}

void *damson_preview_open(int socket, uint32_t role) {
    const char *service;
    switch (role) {
        case 0: service = "org.damson.PictureDecoder"; break;
        case 1: service = "org.damson.ClipPreview"; break;
        case 2: service = "org.damson.ClipPlayer"; break;
        default: return NULL;
    }
    xpc_connection_t peer = xpc_connection_create(service, NULL);
    if (!peer) return NULL;
    if (__builtin_available(macOS 14.4, *)) {
        int failure = xpc_connection_set_peer_entitlement_matches_value_requirement(
            peer, "com.apple.security.app-sandbox", XPC_BOOL_TRUE);
        if (failure) {
            xpc_connection_cancel(peer);
            return NULL;
        }
    } else {
        xpc_connection_cancel(peer);
        return NULL;
    }
    xpc_connection_set_event_handler(peer, ^(xpc_object_t event) { (void)event; });
    xpc_connection_activate(peer);
    xpc_object_t request = xpc_dictionary_create(NULL, NULL, 0);
    xpc_dictionary_set_fd(request, "channel", socket);
    // The entitlement requirement applies to incoming XPC messages. A ready
    // marker on the socket alone cannot authorize sending image bytes.
    dispatch_semaphore_t received = dispatch_semaphore_create(0);
    __block bool accepted = false;
    xpc_connection_send_message_with_reply(peer, request, NULL, ^(xpc_object_t reply) {
        accepted = xpc_get_type(reply) == XPC_TYPE_DICTIONARY
            && xpc_dictionary_get_bool(reply, "ready");
        dispatch_semaphore_signal(received);
    });
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC);
    if (dispatch_semaphore_wait(received, deadline) != 0 || !accepted) {
        xpc_connection_cancel(peer);
        return NULL;
    }
    return (__bridge_retained void *)peer;
}

void damson_preview_close(void *owner) {
    xpc_connection_t peer = (__bridge_transfer xpc_connection_t)owner;
    xpc_connection_cancel(peer);
}
