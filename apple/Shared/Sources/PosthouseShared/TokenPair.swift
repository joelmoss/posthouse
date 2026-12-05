import PosthouseEngine

/// Shows a pair by its Device ID only, as the engine's Rust `Debug` does, so
/// neither token reaches a log, a crash report or the debugger.
extension TokenPair: CustomStringConvertible, CustomDebugStringConvertible,
    CustomReflectable
{
    public var description: String {
        "TokenPair(deviceId: \(deviceId), ...)"
    }

    public var debugDescription: String {
        description
    }

    public var customMirror: Mirror {
        Mirror(self, children: ["deviceId": deviceId], displayStyle: .struct)
    }
}
