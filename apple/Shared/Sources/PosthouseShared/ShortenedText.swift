extension String {
    /// The start of it, if it is longer than this. Whoever writes a subject can make it any length,
    /// and anything can be pasted as an address, which would push what matters out of sight.
    public func shortened(to most: Int) -> String {
        // Counting all of a very long one would take a while.
        prefix(most + 1).count > most ? "\(prefix(most - 1))…" : self
    }

    /// Both ends of it, if it is longer than this. The end of a file's name says what it is.
    public func shortenedInside(to most: Int) -> String {
        guard prefix(most + 1).count > most else { return self }
        let end = most / 2
        return "\(prefix(most - 1 - end))…\(suffix(end))"
    }
}
