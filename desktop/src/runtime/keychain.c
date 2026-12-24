// The only Keychain operations are for Damson's own local profile secrets.
// Account names are random profile identifiers. Never request a list of items.
#include <CoreFoundation/CoreFoundation.h>
#include <Security/Security.h>
#include <stdint.h>

enum { key_size = 32, id_size = 32 };

static CFMutableDictionaryRef query(const uint8_t *id) {
    CFStringRef account = CFStringCreateWithBytes(NULL, id, id_size, kCFStringEncodingASCII, false);
    if (!account) return NULL;
    CFMutableDictionaryRef q = CFDictionaryCreateMutable(NULL, 0,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (q) {
        CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
        CFDictionarySetValue(q, kSecAttrService, CFSTR("Damson.LocalProfile.v1"));
        CFDictionarySetValue(q, kSecAttrAccount, account);
        CFDictionarySetValue(q, kSecAttrSynchronizable, kCFBooleanFalse);
    }
    CFRelease(account);
    return q;
}

int32_t damson_store(const uint8_t *id, const uint8_t *key) {
    CFMutableDictionaryRef q = query(id);
    if (!q) return errSecAllocate;
    CFDataRef value = CFDataCreate(NULL, key, key_size);
    OSStatus status = errSecAllocate;
    if (value) {
        CFDictionarySetValue(q, kSecValueData, value);
        CFDictionarySetValue(q, kSecAttrLabel, CFSTR("Damson profile"));
        status = SecItemAdd(q, NULL);
        CFRelease(value);
    }
    CFRelease(q);
    return status;
}

int32_t damson_load(const uint8_t *id, uint8_t *key) {
    CFMutableDictionaryRef q = query(id);
    if (!q) return errSecAllocate;
    CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitOne);
    CFDictionarySetValue(q, kSecReturnData, kCFBooleanTrue);
    CFTypeRef value = NULL;
    OSStatus status = SecItemCopyMatching(q, &value);
    CFRelease(q);
    if (status == errSecSuccess) {
        if (value && CFGetTypeID(value) == CFDataGetTypeID() && CFDataGetLength(value) == key_size)
            CFDataGetBytes(value, CFRangeMake(0, key_size), key);
        else
            status = errSecDecode;
    }
    if (value) CFRelease(value);
    return status;
}

int32_t damson_remove(const uint8_t *id) {
    CFMutableDictionaryRef q = query(id);
    if (!q) return errSecAllocate;
    OSStatus status = SecItemDelete(q);
    CFRelease(q);
    return status;
}
