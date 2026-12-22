import Foundation

/// Facts about the product shared by every Apple app.
public enum Posthouse {
    public static let name = "Posthouse"

    /// The Keychain access group the token pair is kept in, shared by the
    /// Mac app, the iPhone app and its notification extension (ADR 0023).
    /// The apps' `keychain-access-groups` entitlements list it.
    public static let keychainAccessGroup = "B898J443L9.email.posthouse.shared"

    /// The host a server URL names, such as `posthouse.email`, which keeps
    /// each server's sign-in and mail apart on one device.
    static func host(of serverURL: String) -> String {
        URL(string: serverURL)?.host() ?? serverURL
    }

    /// What the app's words call the device it runs on.
    static var device: String {
        #if os(macOS)
            "Mac"
        #else
            "iPhone"
        #endif
    }
}
