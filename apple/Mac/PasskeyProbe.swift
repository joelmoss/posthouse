#if DEBUG
import AppKit
import AuthenticationServices
import PosthouseShared

/// Throwaway, for #69: proves a passkey made on the local website signs in
/// from the app, through the system's passkey sheet and the engine's `Auth`.
/// It shows only whether a token pair came back, never the tokens, and keeps
/// nothing. The real sign-in screens replace it.
@MainActor
final class PasskeyProbe: NSObject {
    private static let serverURL = "https://posthouse.localhost"

    private let window: NSWindow
    private let status = NSTextField(labelWithString: "")
    private var auth: Auth?
    private var controller: ASAuthorizationController?

    init(window: NSWindow) {
        self.window = window
        super.init()

        let button = NSButton(
            title: "Sign in with a passkey (test)", target: self, action: #selector(signIn))
        status.alignment = .center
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

    @objc private func signIn() {
        status.stringValue = "Asking \(Self.serverURL) for a challenge…"
        Task {
            do {
                let auth = try Auth(serverUrl: Self.serverURL, app: Self.app)
                let options = try await auth.passkeyBegin()
                guard let challenge = Data(base64URLEncoded: options.challenge) else {
                    status.stringValue = "The challenge wasn't base64url."
                    return
                }
                self.auth = auth

                let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(
                    relyingPartyIdentifier: options.rpId)
                let request = provider.createCredentialAssertionRequest(challenge: challenge)
                let controller = ASAuthorizationController(authorizationRequests: [request])
                controller.delegate = self
                controller.presentationContextProvider = self
                self.controller = controller
                controller.performRequests()
            } catch {
                status.stringValue = "Failed: \(error)"
            }
        }
    }

    private func finish(_ credential: ASAuthorizationPlatformPublicKeyCredentialAssertion) {
        guard let auth else { return }
        let assertion = Assertion(
            id: credential.credentialID.base64URLEncodedString(),
            clientDataJson: credential.rawClientDataJSON.base64URLEncodedString(),
            authenticatorData: credential.rawAuthenticatorData.base64URLEncodedString(),
            signature: credential.signature.base64URLEncodedString(),
            userHandle: credential.userID.base64URLEncodedString()
        )
        let device = NewDevice(name: Host.current().localizedName ?? "Mac", platform: .mac)
        status.stringValue = "Signing in…"
        Task {
            do {
                _ = try await auth.passkeyFinish(assertion: assertion, device: device)
                status.stringValue = "Signed in: the server returned a token pair."
            } catch {
                status.stringValue = "Sign-in failed: \(error)"
            }
        }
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

extension PasskeyProbe: ASAuthorizationControllerDelegate {
    nonisolated func authorizationController(
        controller: ASAuthorizationController,
        didCompleteWithAuthorization authorization: ASAuthorization
    ) {
        MainActor.assumeIsolated {
            guard
                let credential = authorization.credential
                    as? ASAuthorizationPlatformPublicKeyCredentialAssertion
            else {
                status.stringValue = "The sheet returned something other than a passkey."
                return
            }
            finish(credential)
        }
    }

    nonisolated func authorizationController(
        controller: ASAuthorizationController, didCompleteWithError error: any Error
    ) {
        MainActor.assumeIsolated {
            status.stringValue = "The passkey sheet failed: \(error.localizedDescription)"
        }
    }
}

extension PasskeyProbe: ASAuthorizationControllerPresentationContextProviding {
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
