extension String {
    /// The start of it, if it is longer than this. Whoever writes a subject can make it any length,
    /// and anything can be pasted as an address, which would push what matters out of sight.
    public func shortened(to most: Int) -> String {
        // Counting all of a very long one would take a while.
        prefix(most + 1).count > most ? "\(prefix(most - 1))…" : self
    }
}
