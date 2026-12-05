/// Facts about the product shared by every Apple app.
public enum Posthouse {
    public static let name = "Posthouse"

    /// The Keychain access group the token pair is kept in, shared by the
    /// Mac app, the iPhone app and its notification extension (ADR 0023).
    /// The apps' `keychain-access-groups` entitlements list it.
    public static let keychainAccessGroup = "B898J443L9.email.posthouse.shared"
}
