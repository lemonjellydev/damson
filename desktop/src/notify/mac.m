// Banners through UserNotifications, and sounds and the dock badge through AppKit.
// All functions except the callbacks run on the main thread.
#import <AppKit/AppKit.h>
#import <UserNotifications/UserNotifications.h>

typedef void (*Picked)(const char *id);
typedef void (*Permitted)(bool yes);

static Picked picked;
static Permitted permitted;
// Banners that are still wanted. Permission can arrive after the news was read.
static NSMutableSet<NSString *> *wanted;
static NSSound *sound;

@interface DamsonAlerts : NSObject <UNUserNotificationCenterDelegate>
@end

@implementation DamsonAlerts
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
    didReceiveNotificationResponse:(UNNotificationResponse *)response
             withCompletionHandler:(void (^)(void))done {
    (void)center;
    if ([response.actionIdentifier isEqualToString:UNNotificationDefaultActionIdentifier]) {
        picked(response.notification.request.identifier.UTF8String);
    }
    done();
}
- (void)userNotificationCenter:(UNUserNotificationCenter *)center
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))done {
    (void)center;
    (void)notification;
    // The window came to the front in the meantime and shows the news itself.
    done(UNNotificationPresentationOptionNone);
}
@end

static DamsonAlerts *delegate;

// The framework raises an exception for a program outside an app bundle.
static UNUserNotificationCenter *center(void) {
    return delegate ? UNUserNotificationCenter.currentNotificationCenter : nil;
}

void damson_notify_start(Picked on_picked, Permitted on_permitted) {
    picked = on_picked;
    permitted = on_permitted;
    wanted = [NSMutableSet set];
    NSBundle *bundle = NSBundle.mainBundle;
    if (bundle.bundleIdentifier && [bundle.bundlePath hasSuffix:@".app"]) {
        delegate = [DamsonAlerts new];
        center().delegate = delegate;
    }
}

// The caller keeps the data for the whole run.
void damson_notify_play(const uint8_t *wav, size_t size, bool repeat) {
    [sound stop];
    NSData *data = [NSData dataWithBytesNoCopy:(void *)wav length:size freeWhenDone:NO];
    sound = [[NSSound alloc] initWithData:data];
    sound.loops = repeat;
    [sound play];
}

// The system only takes a file, which it moves to its own folder and deletes with the banner.
static UNNotificationAttachment *attach(NSData *png) {
    if (!png.length) return nil;
    NSString *name = [NSUUID.UUID.UUIDString stringByAppendingPathExtension:@"png"];
    NSURL *file = [NSFileManager.defaultManager.temporaryDirectory URLByAppendingPathComponent:name];
    if (![png writeToURL:file atomically:NO]) {
        [NSFileManager.defaultManager removeItemAtURL:file error:nil];
        return nil;
    }
    UNNotificationAttachment *picture = [UNNotificationAttachment attachmentWithIdentifier:@"" URL:file options:nil error:nil];
    if (!picture) [NSFileManager.defaultManager removeItemAtURL:file error:nil];
    return picture;
}

// `wav` is null for a silent banner. It is played here only if there is no banner.
void damson_notify_show(const char *id, const char *title, const char *text, const uint8_t *png, size_t length,
                        const uint8_t *wav, size_t size) {
    NSString *name = @(id);
    UNMutableNotificationContent *content = [UNMutableNotificationContent new];
    content.title = @(title) ?: @"";
    content.body = @(text) ?: @"";
    // The system leaves this sound out while a Focus is on.
    if (wav) content.sound = UNNotificationSound.defaultSound;
    if (!name) return;
    if (!center()) {
        if (wav) damson_notify_play(wav, size, false);
        return;
    }
    NSData *face = [NSData dataWithBytes:png length:length];
    [wanted addObject:name];
    UNAuthorizationOptions options =
        UNAuthorizationOptionAlert | UNAuthorizationOptionSound | UNAuthorizationOptionBadge;
    // Asks the user only once. Later calls report the choice.
    [center() requestAuthorizationWithOptions:options
                            completionHandler:^(BOOL yes, NSError *error) {
        (void)error;
        permitted(yes);
        dispatch_async(dispatch_get_main_queue(), ^{
            if (![wanted containsObject:name]) return;
            if (!yes) {
                // Keep a call ringing.
                if (wav && !sound.loops) damson_notify_play(wav, size, false);
                return;
            }
            // Only now, so that a refusal leaves no file behind.
            UNNotificationAttachment *picture = attach(face);
            if (picture) content.attachments = @[ picture ];
            NSURL *file = picture.URL;
            [center() addNotificationRequest:[UNNotificationRequest requestWithIdentifier:name content:content trigger:nil]
                       withCompletionHandler:^(NSError *problem) {
                // The system took the file only if it took the banner.
                if (problem && file) [NSFileManager.defaultManager removeItemAtURL:file error:nil];
            }];
        });
    }];
}

void damson_notify_clear(const char *id) {
    NSString *name = @(id);
    if (!name || !center()) return;
    [wanted removeObject:name];
    [center() removePendingNotificationRequestsWithIdentifiers:@[ name ]];
    [center() removeDeliveredNotificationsWithIdentifiers:@[ name ]];
}

void damson_notify_hush(void) {
    [sound stop];
    sound = nil;
}

void damson_notify_badge(uint32_t count) {
    NSString *label = count > 99 ? @"99+" : count ? [NSString stringWithFormat:@"%u", count] : nil;
    NSApp.dockTile.badgeLabel = label;
}
