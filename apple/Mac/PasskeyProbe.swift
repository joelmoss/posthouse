#if DEBUG
import AppKit
import AuthenticationServices
import PosthouseShared
import SystemConfiguration

/// Throwaway, for #69: proves a passkey made on the local website signs in
/// from the app, through the system's passkey sheet and the engine's `Auth`.
/// It shows only whether a token pair came back, never the tokens, and keeps
/// nothing. The real sign-in screens replace it.
@MainActor
final class PasskeyProbe: NSObject {
    private static let serverURL = "https://posthouse.localhost"

    private let window: NSWindow
    private let status = NSTextField(labelWithString: "")
    private var button: NSButton!
    private var auth: Auth?
    private var controller: ASAuthorizationController?

    init(window: NSWindow) {
        self.window = window
        super.init()

        button = NSButton(
            title: "Sign in with a passkey (test)", target: self, action: #selector(signIn))
        status.alignment = .center
        status.maximumNumberOfLines = 0
        status.preferredMaxLayoutWidth = 900
        let stack = NSStackView(views: [button, status])
        stack.orientation = .vertical
        stack.spacing = 12
        stack.translatesAutoresizingMaskIntoConstraints = false

        let content = NSView()
        content.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.centerXAnchor.constraint(equalTo: content.centerXAnchor),
            stack.centerYAnchor.constraint(equalTo: content.centerYAnchor),
        ])
        window.contentView = content
    }

    /// One sign-in at a time: a second would replace the first's challenge,
    /// and the first's answer would then be checked against the wrong one.
    @objc private func signIn() {
        button.isEnabled = false
        status.stringValue = "Asking \(Self.serverURL) for a challenge…"
        Task {
            do {
                let auth = try Auth(serverUrl: Self.serverURL, app: Self.app)
                let options = try await auth.passkeyBegin()
                guard let challenge = Data(base64URLEncoded: options.challenge) else {
                    end("The challenge wasn't base64url.")
                    return
                }
                self.auth = auth

                let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(
                    relyingPartyIdentifier: options.rpId)
                let request = provider.createCredentialAssertionRequest(challenge: challenge)
                // The server requires user verification, so the sheet must ask
                // for Touch ID or the Mac's password, not leave it optional.
                request.userVerificationPreference = .init(rawValue: options.userVerification)
                let controller = ASAuthorizationController(authorizationRequests: [request])
                controller.delegate = self
                controller.presentationContextProvider = self
                self.controller = controller
                controller.performRequests()
            } catch {
                end("Failed: \(error)")
            }
        }
    }

    private func finish(_ answer: SheetAnswer) {
        guard let auth else { return end("No sign-in was waiting for the sheet.") }
        let assertion = Assertion(
            id: answer.credentialID.base64URLEncodedString(),
            clientDataJson: answer.clientDataJSON.base64URLEncodedString(),
            authenticatorData: answer.authenticatorData.base64URLEncodedString(),
            signature: answer.signature.base64URLEncodedString(),
            userHandle: answer.userID.base64URLEncodedString()
        )
        let device = NewDevice(name: Self.computerName, platform: .mac)
        status.stringValue = "Signing in…"
        Task {
            do {
                _ = try await auth.passkeyFinish(assertion: assertion, device: device)
                end("Signed in: the server returned a token pair.")
            } catch {
                end("Sign-in failed: \(error). \(Self.describe(answer))")
            }
        }
    }

    /// Shows how the sign-in ended, and allows another.
    private func end(_ message: String) {
        status.stringValue = message
        auth = nil
        controller = nil
        button.isEnabled = true
    }

    /// The Mac's name from Sharing settings. Unlike `Host.current()`, it never
    /// waits on DNS.
    private static var computerName: String {
        SCDynamicStoreCopyComputerName(nil, nil) as String? ?? "Mac"
    }

    /// What the server checks besides the signature, for a failed sign-in:
    /// the origin and type in the client data, and whether the authenticator
    /// says the user was present and verified. None of it is secret.
    private static func describe(_ answer: SheetAnswer) -> String {
        let client = (try? JSONSerialization.jsonObject(with: answer.clientDataJSON))
            as? [String: Any] ?? [:]
        let data = answer.authenticatorData
        let flags = data.count > 32 ? data[data.startIndex + 32] : 0
        return "origin \(client["origin"] ?? "none"), type \(client["type"] ?? "none"), "
            + "present \(flags & 0x01 != 0), verified \(flags & 0x04 != 0)"
    }

    private static var app: AppVersion {
        let info = Bundle.main.infoDictionary ?? [:]
        return AppVersion(
            platform: .mac,
            version: info["CFBundleShortVersionString"] as? String ?? "0",
            build: info["CFBundleVersion"] as? String ?? "0"
        )
    }
}

/// The passkey sheet's answer, copied out of the system's object so it can
/// cross to the main actor.
private struct SheetAnswer: Sendable {
    let credentialID: Data
    let clientDataJSON: Data
    let authenticatorData: Data
    let signature: Data
    let userID: Data

    init(_ credential: ASAuthorizationPlatformPublicKeyCredentialAssertion) {
        credentialID = credential.credentialID
        clientDataJSON = credential.rawClientDataJSON
        authenticatorData = credential.rawAuthenticatorData ?? Data()
        signature = credential.signature ?? Data()
        userID = credential.userID ?? Data()
    }
}

// Apple doesn't say which thread these are called on, so each hops to the
// main actor rather than assume it is already there.
extension PasskeyProbe: ASAuthorizationControllerDelegate {
    nonisolated func authorizationController(
        controller: ASAuthorizationController,
        didCompleteWithAuthorization authorization: ASAuthorization
    ) {
        let credential =
            authorization.credential as? ASAuthorizationPlatformPublicKeyCredentialAssertion
        let answer = credential.map(SheetAnswer.init)
        Task { @MainActor in
            guard let answer else {
                return end("The sheet returned something other than a passkey.")
            }
            finish(answer)
        }
    }

    nonisolated func authorizationController(
        controller: ASAuthorizationController, didCompleteWithError error: any Error
    ) {
        let message = error.localizedDescription
        Task { @MainActor in
            end("The passkey sheet failed: \(message)")
        }
    }
}

extension PasskeyProbe: ASAuthorizationControllerPresentationContextProviding {
    // This one must answer at once, so it can't hop. AppKit asks for a window
    // from the main thread, the only thread a window may be used on.
    nonisolated func presentationAnchor(for controller: ASAuthorizationController)
        -> ASPresentationAnchor
    {
        MainActor.assumeIsolated { window }
    }
}

extension Data {
    fileprivate init?(base64URLEncoded string: String) {
        var base64 = string.replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        base64 += String(repeating: "=", count: (4 - base64.count % 4) % 4)
        self.init(base64Encoded: base64)
    }

    fileprivate func base64URLEncodedString() -> String {
        base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }
}
#endif
