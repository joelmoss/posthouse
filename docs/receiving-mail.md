# Receiving mail

How Posthouse reads a message that arrives (build plan, step 7). This page
starts with how a message is read. The ingest worker, storage and the rest
of step 7 are added as they are built.

## Reading a message

The `mime` crate (`crates/mime/`) reads a raw message and gives every field
a Message row holds, its threading keys, its snippet and its attachments. It
is plain code with no I/O, built on the `mail-parser` crate, so the engine
can use it too. Its tests run it on the sample messages in
`crates/mime/tests/samples/`.

**Fields.** `date` is the `Date` header in UTC, or null if it is missing or
unreadable. `from`, `to`, `cc` and `reply_to` are lists of `{name, address}`:
groups are flattened into their members, and an entry with no address is left
out. `subject` is decoded, and `""` if missing. `message_id` keeps its angle
brackets, as in the sync spec, such as `<CAF3x9@mail.example.org>`.

**Malformed messages never fail.** Broken MIME, junk headers and a charset
that can't be decoded give whatever fields could be read. Text in an unknown
charset is read as UTF-8, with bytes that aren't valid replaced. Bytes that
aren't a message at all, such as an empty file, give empty fields.

### Threading keys

- **`in_reply_to` and `references`** are the Message-IDs in those headers,
  in the same form as `message_id`, with angle brackets.
- **The subject key** is what a reply's subject is compared against, to tell
  whether it still belongs to its Thread. It is the subject without its
  prefixes, in lower case, with runs of whitespace made one space. The
  prefixes are `Re:`, `Fwd:` and `Fw:` in any case, however often they
  repeat, the common foreign ones such as `AW:`, `SV:` and `VS:`, the French
  spacing `RE :`, and `[list-tag]`s. So `Re: [dev-list] AW: Release notes`
  and `release   notes` have the same key.

`mail-parser` decides what a prefix is. It also strips any word of up to
four letters before a colon at the start, so `Note: lunch` has the key
`lunch`. Both sides of a comparison are stripped the same way, so this
only makes a split slightly less likely.

### The snippet

The snippet is up to about 200 characters of the message's text, for the
message list:

1. The text is the `text/plain` body. When there is none, it is the HTML
   body turned into text, with every `<blockquote>` and what it holds taken
   out first, since that is where an HTML reply puts the message it quotes.
   Comments are passed over. A blockquote that is never closed is kept, with
   everything after it.
2. Quoted lines, those starting with `>`, are dropped. So is a line that
   starts with `On ` and ends with `wrote:`. Gmail wraps a long one into two
   lines, and those two are dropped only when a quote or nothing comes after
   them.
3. Whitespace, line breaks included, is collapsed to single spaces.
4. A text longer than 200 characters is cut at the last space within the
   final 20, or at 200 characters if there is none.

### Attachments

An attachment is any part marked `Content-Disposition: attachment`, any
part with a filename, or a forwarded message (`message/rfc822`). Two kinds
are left out, since they show in the message:

- A part whose `Content-ID` the HTML uses as `cid:`: an inline image.
- A text part that `mail-parser` shows as part of the body, even with a
  filename.

Apple Mail marks every attachment as inline, so a part marked inline with a
filename is still an attachment when it doesn't show in the body.

A forwarded message is one attachment, with or without a name. The parts
inside it aren't listed.

Each attachment has its part number, its filename (or null), its MIME type in
lower case and its size in bytes once decoded, as in the sync spec.

**Part numbers** are IMAP's:

- A message that isn't multipart has one part, `1`, its body.
- The parts of a multipart are numbered `1`, `2` and on, and their own
  parts `1.1`, `1.2` and so on.
- Inside a forwarded message numbered `4`, its parts are `4.1`, `4.2` and
  on, or `4.1` alone is its body if it has one part.

`decode_part` decodes one part by its number, for
`/raw/{hash}/parts/{part}`. It undoes base64 or quoted-printable and gives
the bytes with the part's MIME type, filename and `charset`. A text part's
bytes stay in its own charset, so the server sends that charset in its
`Content-Type`. A number that names no part gives nothing.
