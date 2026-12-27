// Registered shortcuts for the app. The system reports only these combinations.
// Do not replace this with an event tap, which would observe all keyboard input.
// Call every function on the main thread.
#include <Carbon/Carbon.h>
#include <stdbool.h>
#include <stdint.h>

enum { signature = 'dmsn' };

static EventHandlerRef handler;
static void (*report)(uint32_t id, bool down);

static OSStatus hear(EventHandlerCallRef next, EventRef event, void *context) {
    (void)next;
    (void)context;
    EventHotKeyID key;
    OSStatus status = GetEventParameter(event, kEventParamDirectObject, typeEventHotKeyID,
        NULL, sizeof key, NULL, &key);
    if (status != noErr || key.signature != signature) return eventNotHandledErr;
    report(key.id, GetEventKind(event) == kEventHotKeyPressed);
    return noErr;
}

// Find the key that types a character without modifiers. Limit the search to the
// main block, because the keypad repeats its characters.
int32_t damson_hotkey_code(uint16_t character) {
    TISInputSourceRef source = TISCopyCurrentKeyboardLayoutInputSource();
    if (!source) return -1;
    int32_t found = -1;
    CFDataRef data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
    const UCKeyboardLayout *layout = data ? (const UCKeyboardLayout *)CFDataGetBytePtr(data) : NULL;
    for (UInt16 code = 0; layout && found < 0 && code <= kVK_ANSI_Grave; code++) {
        UInt32 dead = 0;
        UniCharCount length = 0;
        UniChar text[4];
        OSStatus status = UCKeyTranslate(layout, code, kUCKeyActionDisplay, 0, LMGetKbdType(),
            kUCKeyTranslateNoDeadKeysMask, &dead, 4, &length, text);
        if (status == noErr && length == 1 && text[0] == character) found = code;
    }
    CFRelease(source);
    return found;
}

static bool number(CFDictionaryRef entry, CFStringRef name, int64_t *value) {
    CFTypeRef found = CFDictionaryGetValue(entry, name);
    return found && CFGetTypeID(found) == CFNumberGetTypeID()
        && CFNumberGetValue(found, kCFNumberSInt64Type, value);
}

// Shortcuts from the system settings win without an error, so look for them first.
static bool used_by_system(uint32_t code, uint32_t modifiers) {
    const int64_t mask = cmdKey | shiftKey | optionKey | controlKey;
    CFArrayRef all = NULL;
    if (CopySymbolicHotKeys(&all) != noErr || !all) return false;
    bool used = false;
    for (CFIndex i = 0; !used && i < CFArrayGetCount(all); i++) {
        CFDictionaryRef entry = CFArrayGetValueAtIndex(all, i);
        int64_t key, held;
        used = CFDictionaryGetValue(entry, kHISymbolicHotKeyEnabled) == kCFBooleanTrue
            && number(entry, kHISymbolicHotKeyCode, &key) && key == code
            && number(entry, kHISymbolicHotKeyModifiers, &held) && (held & mask) == modifiers;
    }
    CFRelease(all);
    return used;
}

void damson_hotkey_release(void *key) {
    UnregisterEventHotKey(key);
}

// Returns NULL if the combination is not available.
void *damson_hotkey_register(uint32_t id, uint32_t code, uint32_t modifiers,
    void (*callback)(uint32_t id, bool down)) {
    if (used_by_system(code, modifiers)) return NULL;
    report = callback;
    if (!handler) {
        const EventTypeSpec types[] = {
            {kEventClassKeyboard, kEventHotKeyPressed},
            {kEventClassKeyboard, kEventHotKeyReleased},
        };
        if (InstallEventHandler(GetApplicationEventTarget(), hear, 2, types, NULL, &handler) != noErr)
            return NULL;
    }
    // Without the exclusive option, a second Damson would share the key silently.
    const EventHotKeyID name = {signature, id};
    EventHotKeyRef key = NULL;
    OSStatus status = RegisterEventHotKey(code, modifiers, name, GetApplicationEventTarget(),
        kEventHotKeyExclusive, &key);
    return status == noErr ? key : NULL;
}

// Ask about this one key only. False also covers a system that refuses to answer.
bool damson_hotkey_down(uint32_t code) {
    return CGEventSourceKeyState(kCGEventSourceStateHIDSystemState, (CGKeyCode)code);
}
