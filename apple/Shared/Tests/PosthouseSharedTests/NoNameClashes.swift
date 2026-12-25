import Foundation
import os
import SwiftUI

import PosthouseShared

// Compiles only if no name the bindings export, which `PosthouseShared`
// re-exports, clashes with SwiftUI's, Foundation's or os's. It doesn't
// import Testing, whose `Attachment` an app file never sees.

struct ReaderProbe: View {
    let view: MailView
    let label: MailLabel
    let message: Body
    let logger = Logger(subsystem: "email.posthouse", category: "probe")

    var body: some View {
        Label(message.html, systemImage: label.name)
    }
}

func everyExportedName(
    _: Auth, _: Engine, _: AppVersion, _: Assertion, _: Attachment, _: Body,
    _: EngineConfig, _: MailLabel, _: MailView, _: Mailbox, _: Message,
    _: NewDevice, _: Part, _: PasskeyOptions, _: Person, _: Row, _: TokenPair,
    _: Flag, _: KeptStore, _: LostChanges, _: LabelRole, _: LogLevel, _: Platform,
    _: SignedIn, _: SignedOutReason, _: SyncStatus, _: EngineError, _: TokenSaveError,
    _: any EngineLogger, _: any Observer, _: any TokenStore
) {}
