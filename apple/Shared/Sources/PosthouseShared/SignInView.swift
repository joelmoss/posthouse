import AuthenticationServices
import SwiftUI

/// The signed-out screen: a passkey first, then a Sign-in address and
/// password. Signing in hands the token pair to the session, which keeps it
/// and opens the engine.
public struct SignInView: View {
    private let session: Session
    /// What the server lists this Device as.
    private let device: NewDevice

    @Environment(\.authorizationController) private var authorizationController
    @State private var address = ""
    @State private var password = ""
    @State private var working: Method?
    @State private var message: String?
    @FocusState private var focus: Field?

    private enum Method { case passkey, password, deletingKeptMail }
    private enum Field { case address, password }

    public init(session: Session, device: NewDevice) {
        self.session = session
        self.device = device
    }

    public var body: some View {
        VStack(spacing: 0) {
            header
                .padding(.bottom, 28)

            if let notice {
                Label(notice.text, systemImage: "info.circle.fill")
                    .font(.callout)
                    // All of it, however many lines that takes.
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(12)
                    .background(.quaternary.opacity(0.6), in: .rect(cornerRadius: 8))
                    .padding(.bottom, 20)
            }

            Button {
                Task { await signInWithPasskey() }
            } label: {
                HStack(spacing: 8) {
                    if working == .passkey {
                        ProgressView().controlSize(.small)
                    } else {
                        Image(systemName: "person.badge.key.fill")
                    }
                    Text("Sign In with a Passkey")
                }
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
            .disabled(working != nil)

            divider
                .padding(.vertical, 20)

            VStack(spacing: 10) {
                TextField("Sign-in address", text: $address)
                    .textContentType(.username)
                    .focused($focus, equals: .address)
                    .onSubmit { focus = .password }
                SecureField("Password", text: $password)
                    .textContentType(.password)
                    .focused($focus, equals: .password)
                    .onSubmit { Task { await signInWithPassword() } }
            }
            .textFieldStyle(.roundedBorder)
            .controlSize(.large)
            .disabled(working != nil)

            Button {
                Task { await signInWithPassword() }
            } label: {
                HStack(spacing: 8) {
                    if working == .password {
                        ProgressView().controlSize(.small)
                    }
                    Text("Sign In with Password")
                }
                .frame(maxWidth: .infinity)
            }
            .controlSize(.large)
            .padding(.top, 12)
            .disabled(working != nil || !canUsePassword)

            Text(message ?? " ")
                .font(.callout)
                .foregroundStyle(.red)
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity, minHeight: 36, alignment: .top)
                .padding(.top, 14)
                .opacity(message == nil ? 0 : 1)
                .accessibilityHidden(message == nil)
        }
        .frame(width: 320)
        .padding(.horizontal, 48)
        .padding(.top, 36)
        .padding(.bottom, 20)
        // It is above where the keyboard starts, so VoiceOver would pass it by.
        .onChange(of: notice, initial: true) {
            if let notice { VoiceOver.say(notice.text, quietly: true) }
        }
        .animation(.default, value: message)
        .animation(.default, value: working)
        .alert(
            "Delete the mail kept on this \(Posthouse.device)?",
            // The session clears it as either button is pressed.
            isPresented: Binding(get: { session.keptMail != nil }, set: { _ in }),
            presenting: session.keptMail
        ) { _ in
            Button("Delete and Sign In", role: .destructive) { Task { await deleteKeptMail() } }
            // Return's button, so a second Return on the password, just as this appears, deletes
            // nothing.
            Button("Cancel", role: .cancel) { session.cancelSignIn() }
                .keyboardShortcut(.defaultAction)
        } message: { kept in
            Text(kept.text)
        }
    }

    /// Why the last sign-in ended, if there is something to say.
    private var notice: SignedOutNotice? {
        guard case .signedOut(let notice) = session.state else { return nil }
        return notice
    }

    private var header: some View {
        VStack(spacing: 10) {
            Image(systemName: "envelope.fill")
                .font(.system(size: 40, weight: .regular))
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            Text("Sign In to Posthouse")
                .font(.title2.weight(.semibold))
            Text("Use the passkey or password you made on the website.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var divider: some View {
        HStack(spacing: 10) {
            VStack { Divider() }
            Text("or").font(.callout).foregroundStyle(.secondary)
            VStack { Divider() }
        }
    }

    private var canUsePassword: Bool {
        !address.trimmingCharacters(in: .whitespaces).isEmpty && !password.isEmpty
    }

    // MARK: - Signing in

    private func signInWithPasskey() async {
        await run(.passkey) {
            let auth = try session.makeAuth()
            let options = try await auth.passkeyBegin()
            guard let challenge = Data(base64URLEncoded: options.challenge) else {
                throw EngineError.Bug(reason: "the passkey challenge wasn't base64url")
            }
            let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(
                relyingPartyIdentifier: options.rpId)
            let request = provider.createCredentialAssertionRequest(challenge: challenge)
            // The server requires user verification, so the sheet asks for
            // Touch ID or the device's password rather than leave it optional.
            request.userVerificationPreference = .init(rawValue: options.userVerification)

            let result = try await authorizationController.performRequest(request)
            guard case .passkeyAssertion(let credential) = result else {
                throw EngineError.Bug(reason: "the passkey sheet answered with something else")
            }
            // The SDK doesn't promise these, so a missing one fails the
            // sign-in rather than the app.
            guard let authenticatorData = credential.rawAuthenticatorData,
                let signature = credential.signature,
                let userID = credential.userID
            else {
                throw EngineError.Bug(reason: "the passkey sheet's answer was missing a field")
            }
            let assertion = Assertion(
                id: credential.credentialID.base64URLEncodedString(),
                clientDataJson: credential.rawClientDataJSON.base64URLEncodedString(),
                authenticatorData: authenticatorData.base64URLEncodedString(),
                signature: signature.base64URLEncodedString(),
                userHandle: userID.base64URLEncodedString()
            )
            return try await auth.passkeyFinish(assertion: assertion, device: device)
        }
    }

    private func signInWithPassword() async {
        guard canUsePassword, working == nil else { return }
        await run(.password) {
            let auth = try session.makeAuth()
            return try await auth.signInPassword(
                signInAddress: address.trimmingCharacters(in: .whitespaces),
                password: password,
                device: device
            )
        }
    }

    /// Runs one sign-in, then hands its pair to the session, or shows why
    /// it failed.
    private func run(_ method: Method, _ signIn: () async throws -> TokenPair) async {
        working = method
        message = nil
        defer { working = nil }
        do {
            let tokens = try await signIn()
            try await session.signIn(with: tokens)
            password = ""
        } catch {
            message = Self.message(for: error, method: method, report: session.report)
            if method == .password, case EngineError.SignedOut = error {
                password = ""
                focus = .password
            }
        }
    }

    private func deleteKeptMail() async {
        working = .deletingKeptMail
        defer { working = nil }
        do {
            try await session.deleteKeptMailAndSignIn()
        } catch is TokenKeychainError {
            message = "Posthouse couldn’t keep your sign-in in the Keychain."
        } catch is EngineError {
            message = "The mail was deleted, but Posthouse couldn’t finish signing in. Try again."
        } catch {
            message = "Posthouse couldn’t delete the mail kept on this \(Posthouse.device)."
        }
    }

    /// The line shown under the form, or `nil` when there is nothing to
    /// say, as when the passkey sheet was cancelled.
    private static func message(
        for error: any Error, method: Method, report: @Sendable (LogLevel, String) -> Void
    ) -> String? {
        if let error = error as? ASAuthorizationError, error.code == .canceled {
            return nil
        }
        switch error {
        case EngineError.SignedOut:
            return method == .passkey
                ? "Posthouse didn’t accept that passkey."
                : "That Sign-in address and password don’t match."
        case EngineError.Offline:
            return "Posthouse can’t be reached. Check your connection and try again."
        case EngineError.TryLater(let retryAt):
            // A wait past midnight names the day, so it isn't read as today.
            let time =
                Calendar.current.isDateInToday(retryAt)
                ? retryAt.formatted(date: .omitted, time: .shortened)
                : retryAt.formatted(date: .abbreviated, time: .shortened)
            return "Too many tries. Try again at \(time)."
        case EngineError.UpgradeRequired:
            return "This version of Posthouse is too old to sign in. Update it, then try again."
        case is TokenKeychainError:
            // The session has reported it.
            return "Posthouse couldn’t keep your sign-in in the Keychain."
        case let error as ASAuthorizationError:
            report(.warn, "the passkey sheet failed: \(error.code.rawValue)")
            return "The passkey sheet couldn’t finish. Try again, or use your password."
        default:
            report(.error, "sign-in failed: \(error)")
            return "Something went wrong signing in. Try again."
        }
    }
}

extension KeptMail {
    /// What signing in would lose, for the question the sign-in screen asks.
    var text: String {
        let lost =
            "Changes and drafts that haven’t reached the server yet are lost for good."
        switch self {
        case .someoneElses(let addresses):
            let kept: String
            if addresses.isEmpty {
                // Its Mailboxes may have gone, with only drafts left.
                kept = "Mail or drafts from someone else’s sign-in are kept on this "
                    + "\(Posthouse.device). To sign in, Posthouse has to delete them."
            } else {
                kept = "Mail for \(addresses.formatted(.list(type: .and))) is kept on this "
                    + "\(Posthouse.device), from another person’s sign-in. To sign in, Posthouse "
                    + "has to delete it."
            }
            return "\(kept) \(lost)\n\nTo keep them, cancel, and have that person sign in."
        case .unreadable:
            return "Posthouse can’t read the mail kept on this \(Posthouse.device), or can’t tell "
                + "whose it is. This may pass: cancel to keep the mail, then sign in again.\n\n"
                + "To sign in now, Posthouse has to delete it. \(lost)"
        }
    }
}

extension SignedOutNotice {
    /// What the sign-in screen says.
    public var text: String {
        switch self {
        case .deviceRevoked(let lost):
            let loss: String
            switch lost {
            case 0: loss = ""
            case 1:
                loss = "A change made on this \(Posthouse.device) may not have reached the server. "
                    + "If it didn’t, it is lost. "
            default:
                let changes = lost.map { $0.formatted() } ?? "Some"
                loss = "\(changes) changes made on this \(Posthouse.device) may not have reached "
                    + "the server. Any that didn’t are lost. "
            }
            return "This \(Posthouse.device) was signed out of Posthouse. \(loss)"
                + "Sign in again to keep reading your mail."
        case .signInAgain:
            return "Posthouse needs you to sign in again. "
                + "The mail kept on this \(Posthouse.device) hasn’t been deleted."
        case .keychainFailed:
            return "Posthouse couldn’t read your sign-in from the Keychain. Sign in again."
        }
    }
}
