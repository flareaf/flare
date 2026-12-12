# Text (T)

Text from people is cleaned and limited on the device, after decryption
and before sending, because the server cannot read it
(docs/threesix-lineage.md, T1–T9). These
are the rules `core/src/text.rs`, `core/src/text/links.rs` and
`core/src/text/format.rs` keep; the rest of ThreeSix's T-rules join with
the code that needs them.

**T1. A name is one line of at most 64 characters.** Control characters,
bidirectional overrides and isolates, directional marks and zero-width
characters are removed, runs of whitespace become one space, and the
ends are trimmed. A name with nothing left is no name. This holds for a
person's own name, a name inside a chat and a name an invite link
carries.

**T2. A text message is at most 8192 bytes of UTF-8, measured after
cleaning.** Control characters other than line feed and tab are removed,
and so are the characters T1 removes for being invisible, except a
zero-width joiner that holds one extended grapheme cluster together, as in
a family or profession emoji; a joiner that joins nothing is hidden text
and goes. Joiners are judged after every other removed character is gone,
and again until none changes, so cleaning a cleaned text changes nothing
and a sender and its readers keep the same source. A carriage return just
before a line feed ends the line with it, so CRLF is one line feed; any
other one is a control character. Blank lines before the first words and
whitespace-only lines after the last are removed; indentation, tabs,
spaces inside and at the ends of lines, the last line included, and blank
lines between paragraphs stay, so code and lists keep their shape. Nothing
is normalized. A device refuses to send an empty or longer text or edit,
or a longer caption, and says which; it never cuts what a person wrote,
and an agent's formatted send over the limit is refused the same way. On
a cell that offers media, a person's longer text may instead be sent as a
long form (T6); with media off the refusal stands unchanged. A
received text over the limit is cut at the last extended grapheme boundary
that fits, never inside a joined emoji or a flag, and then loses only
whole clusters of whitespace at its end; it is never refused, so a
modified sender cannot make a message vanish; when not even its first
cluster fits, it shows one U+FFFD. In a word that holds a web address,
each removed character, every joiner included, becomes a visible U+FFFD
instead, so that removing it never turns a token T4 refuses into a link.
These are prose's exceptions: a name (T1), an id, a host or an address
keeps nothing hidden, and an ask's question loses its indentation and
trailing spaces too, before the limit is applied.

A linked device's history keeps the cleaner older releases
validate: every joiner out and both ends trimmed. It is applied only to
the copy that leaves; the message on the device keeps its source (E6).

**T3. Untrusted text is drawn as text.** A name or a message is never
markup, a link the app follows by itself, or a command. React's default
escaping is the rule; nothing that renders HTML from a person's text is
added.

**T4. A link is the exact address a person can see, and it does nothing
until they choose.** One native scanner, `scan_links` in
`core/src/text/links.rs`, finds the links of a message for its bubble,
the chat's local Links page, Open and Copy alike. A link is an `http` or
`https` address, its scheme in any case, standing alone between
whitespace, opening brackets or quotes, and trailing prose punctuation;
balanced parentheses stay in it. A message has at most 20, and a text
longer than T2 allows has none. A token that holds credentials, a
backslash, a control, bidirectional or invisible character, another
scheme, no host, or an authority the parser would read another way (an
empty or second port, an encoded host, `127.1`) is no link at all: no
safe-looking prefix of it is salvaged. Fenced blocks and backtick spans
are code and inert, in a person's literal text too, where software text's
fences end exactly where its renderer ends them; an escaped backtick opens
nothing, and a `[label](address)` construct with any marker escaped is
literal and holds no link, brackets nested in its label balancing. Only
ordinary text and captions have links, never
an ask, a contact card or a notice.

Tapping a link opens a sheet; nothing is fetched to draw a link or the
sheet, and a long press, a scroll or a redraw does nothing. The sheet shows
the host on its own (ASCII, an IDN as `xn--`) and the full address exactly
as written, selectable; only its Copy or Open acts. The webview passes back
the checked handle it was given (chat, message, a revision of the exact
text and the edit that produced it, occurrence, destination), never a URL of its own. Core reopens the
message and acts only while it is still visible and that same text still
has that destination at that occurrence; an edit, expiry, deletion or
another account makes the handle stale or missing, and nothing happens.
Copy writes the exact spelling from Rust; Open hands the parsed address to
the system browser. The webview has no clipboard or general opener grant.
Links are text: they need no media on the cell.

A PDF's link annotations are links too, under the same rule: only a Link
annotation whose action is `/URI` names one, and only when its whole
string is an address the scanner would accept as written
(`links::web_address`). `document_page` returns a PDF page's checked
links, at most 200 a page, each with an empty range; the reader places a
button over the annotation and opens the exact-link sheet, and Open
re-reads the verified file, checking the copy, the page, the address at
that place and the address again. `Launch`, `GoToR`, `JavaScript`,
`mailto:` and every other action are inert; an internal destination only
moves the reader.

**T5. Formatted text is a grammar its sender chose, read on the device
from the source.** A text, an edit or a caption may carry `text_format: 1`
([envelopes.md E6](envelopes.md)). The source is still the message: it is
what is copied, quoted, edited, searched and notified, and what a reader
without format v1 shows. How it is drawn is decided per message on the
reading device, by `mode` in `core/src/text/format.rs`:

- An explicit marker decides alone: `1` is format v1, and any other value
  is literal for every author.
- Without a marker, an authenticated agent's text is software text, the
  block subset the app's software renderer drew before v1 (headings,
  lists and fences), unchanged and now projected natively; a person's text
  is literal. A marker never makes its sender software and
  grants nothing: an agent's held send shows its sponsor the literal
  source, and its role and hold are what they are without it.

Format v1 is read line by line:

- A line of three or more backticks or tildes, indented at most three
  spaces, whose info string has only letters, digits, `_`, `.`, `+` or
  `-`, opens a code block; a line of at least as many of the same marker
  and nothing else closes it, or the end of the text does. Its lines are
  drawn as written, never run, and hold no link. The first word of the
  info string, ASCII lower-cased, is the block's `language` when it is 1
  to 32 bytes of `a-z`, `0-9`, `_`, `+`, `.` or `-`; the reading device
  may colour the block's tokens for that language and draws an unknown
  or absent one plain. Colouring changes nothing that is copied.
- `#` to `######` and then a space or tab make a one-line heading.
- `-`, `+` or `*` and then a space or tab make an unordered list item; one
  to nine digits, `.`, and a space or tab make an ordered item with that
  number. Consecutive items of one kind are one list.
- `>` makes a quote line, one space after it skipped; consecutive quote
  lines are one quote.
- A blank line ends a block; any other line joins the paragraph it
  follows. A line indented four or more spaces is paragraph text.

Inside a block, a backtick span is code and holds nothing else; it stays
within a paragraph, a heading, one quoted line or one item, never across a
blank line or into the next block, for the drawing and the Links page
alike. A `[label](address)` outside code is a labeled link only when its
label has something visible and its whole address is a T4 link with no
whitespace: the label is drawn in its place, links never nest, and the
Links page, Open and Copy use the address; a blank label leaves the
construct literal, address and all. A backslash before ASCII punctuation
is drawn as nothing and makes the next character plain, so an escaped
marker leaves a construct literal with no link; `\\` is one backslash, so
in `\\[` the bracket is not escaped. An escaped bracket inside a label is
text and balances nothing. Runs of up to three `*` or `_` pair
with the nearest open run of the same mark: one makes emphasis, two
strong; `_` neither opens nor closes inside a word, and an unmatched run is
text. A bare address is a link as T4 has it. There are no images, tables,
HTML or styles chosen by the sender.

A text has at most 256 blocks and 2048 runs; beyond either a v1 text is
drawn literally, keeping the links its grammar found and the sender's
chosen format (E6), so an edit or a forward keeps it, and an agent's
unmarked text stays software text with no blocks, drawn from its source
as written and folded as before. The result is presentation
data, derived on each reading device from the stored source and the
authenticated author and never sent or stored: blocks of runs, each a
UTF-16 range of the source with its styles, drawn as text (T3). The
composer's preview, `draft`, cleans and measures a draft as a send would
and projects it in the chosen grammar; it stores, fetches and resolves
nothing.

**T6. A long form is read as pages a message's bounds already hold.** On
a cell that offers media, a text over T2's limit may be sent as a long
form ([envelopes.md E10](envelopes.md)): the source cleaned as T2 cleans
a text, at most 1,048,576 bytes, as one `text/markdown` file, with its
excerpt as a v1 caption. The excerpt is the longest prefix that ends
where a v1 block starts outside a fence, as the v1 grammar groups lines
(a fence's first line or the line after its last, and the first line of
each heading, paragraph, list or quote; a line of `#` alone is paragraph
text), within 2,048 bytes and 24 lines; failing that, the last
whitespace within both that is not inside a code span or a
`[label](…)` construct of its block, so it ends no word and makes no
link or code the whole text does not have; then it is cleaned again.
Only 8,192 bytes past that budget are read to decide it: a cut whose
line runs past them is no block start, and when its block does, no cut
follows the first backtick or bracket left open there, so a received
excerpt is checked at the same cost whatever follows it. The file's name
is the first v1 heading with text (as the reader's contents show it),
cleaned as a name and cut to 64 characters, plus `.md`, else
`Document.md`. A long form is never edited
(captions are not, E6), and it is refused with the draft kept when
empty, when it fits one message (send it as text), when no excerpt is
safe, or when it is too long (attach it as a file).

Any markdown document a reader opens, a long form's or a person's `.md`
file, is read from its verified cache, at most 1,048,576 bytes; a larger
one is too large and one that is not UTF-8 or has nothing left after
cleaning is unreadable, and either can still be saved. It is cut into
pages of at most 8,192 bytes, greedily where a v1 block starts outside a
fence (the fences `fence_lines` in `core/src/text/links/code.rs` finds,
exactly as the message scanner does, and the blocks the v1 grammar
groups between them). A fence longer than a page is cut at its lines
into pages that are one code block each, with the fence's language,
never read again as prose; a paragraph or line longer than a page is cut
at a line, then at a grapheme, and only a cluster longer than a page at
a character. Pages beside such a cut are drawn literally. Every other page goes through
the unchanged v1 projection (T5), so T4's 20 links and T5's 256 blocks
and 2,048 runs bound each page exactly as they bound a message, and a
page over them is drawn literally. A document has at most 256 pages; one
the cut would make longer is too large. Nesting, table rows, backtick
and bracket runs are flat literal text under these bounds. The contents
list each heading as its page, its block, its level and its text cleaned
as a label of at most 128 characters, at most 512 of them. Find takes 1
to 256 characters, matches full Unicode case folding natively, page by page,
never across a page and never inside a character, and returns at most
1,000 hits as UTF-16 ranges of their pages. Nothing is kept between
calls, so expiry, deletion or a replaced copy voids the next one. A
link on a page is a T4 link whose handle names the attachment, the page
and a revision of that page's text and the copy it came from; core
checks it against that page as it projects it again. The reader draws only
native's projections. Markdown is never rendered or parsed in the
webview: the app hands its bytes to the webview only to export them, as
an opaque Blob for the system share sheet after the disappearing
warning, the same path as every other file. The media scheme cannot tell
that fetch from any equivalent same-origin request, so it does not gate
on it; it serves a markdown file as `application/octet-stream` with
`Content-Disposition: attachment` and `nosniff`, so no element draws it
as text. Copy all writes the whole cleaned source from Rust. Document
text is indexed and searched nowhere.

A PDF is projected within its own bounds (task 26): core reads at most
`MAX_SEALED`, 2,000 pages, 500,000 objects, nesting 64 deep and 64 MiB
inflated per stream, with fuel and a 2-second clock, off the async
runtime. The reader holds canvases only for the page in view and its
neighbours, each at most 8,388,608 device pixels (higher zoom is scaled
by CSS), zooms from half of fit-width to four times it, gives a page 10
seconds before offering Retry, reads at most 4,000,000 characters for
find and lists at most 500 contents entries 8 deep. Copy takes only the
person's selection on the page's text layer.

**T7. A Word document is parsed on the device into the same reader, and
nothing in it runs.** A DOCX (`…wordprocessingml.document`, its template
and its macro-enabled type) travels as an ordinary encrypted attachment;
the reading device decides what it is by its own parse, never by the
sender's type alone, and no server sees or converts it. Core reads the
verified cache in place (`core/src/document/docx/`), off the async runtime
within 2 seconds, and keeps nothing between calls.

- *Container.* The end record is looked for in the last 64 KiB + 22 bytes;
  at most 2,048 entries, as many as it declares. A name is UTF-8 of at most
  512 bytes with no NUL, no leading `/`, no backslash and no `..` segment,
  unique ignoring case. Every entry is stored or deflated and none is
  encrypted; a CFB/OLE file (a password-protected DOCX or a legacy `.doc`)
  is encrypted. Before any data is read, its local header must name it,
  its method and no encryption as the directory does. A part inflates to
  at most its cap and at most 100:1 past 1 MiB against the compressed
  bytes actually consumed, its size and CRC checked and its compressed
  data consumed exactly, never overlapping a part read before: the main
  part 32 MiB, notes 8 MiB each, styles, numbering, relationships and
  content types 4 MiB each, the text parts 64 MiB together; the clock is
  read at every inflated block. Parts are found only through
  `[Content_Types].xml` and `_rels/.rels`, by whole relationship type
  URIs: exactly one internal officeDocument relationship, each id once, and
  a part read only when its content type is the one its relationship
  expects and its name is no macro project, embedding, ActiveX, custom XML
  or binary part.
- *XML.* Any DOCTYPE is malformed, so no entity is declared or expanded;
  only the predefined entities and numeric references are read, and any
  other named reference is malformed, never deleted. Elements
  nest at most 256 deep with at most 64 attributes, namespace declarations
  counted, and at most 256 bindings in scope; one text node is at most
  1 MiB. A part is read to its end: after the root only whitespace,
  comments and processing instructions. Text and values come out as
  written, control characters included, for T2 and T4 to judge.
  Transitional and Strict namespaces read alike.
- *Never run, never fetched.* Macros, OLE and ActiveX objects, embedded
  documents, `altChunk`, `subDoc`, templates, custom XML data and every
  external target other than a hyperlink's address are never read. Fields
  are never evaluated: only the cached result shows, at most 16 fields
  deep, simple and complex alike, each closed only by its own kind. A
  hyperlink is a link only when its whole
  target as written, at most 2,048 bytes, is a T4 address, and opens only
  through the exact-link sheet; an address written in the text is found as
  in a person's literal text, after T2 cleaned the paragraph's whole words
  (a paragraph whose runs clean differently alone is plain text).
- *Mapping.* Styles resolve through `basedOn` chains of at most 16
  (a cycle is malformed), at most 4,096 styles, an id or reference longer
  than 256 bytes naming none: built-in headings,
  `outlineLvl` and Title become headings, Quote a quote, preformatted and
  code styles code. Bold and italic come from the run, its style, the
  paragraph's style and the defaults; colour, size, font, underline and
  highlight are dropped. Lists carry their depth and the marker the
  document prints (`3.(b)`, `iv.`), at most 32 bytes, counted with the
  list's `lvlRestart` and `startOverride`. Tables keep header rows, column
  spans and merged cells (empty after the first); a nested table is
  written once into its cell, deeper ones apart by spaces, the clock read
  at every row, a table wider than 64 columns or a row larger
  than a page becomes paragraphs (its head still drawn once), and a row has
  at most 1,024 cells. An embedded PNG or JPEG is shown when its whole
  header (a PNG's IHDR with its CRC, a JPEG's start-of-frame segment) says
  it is at most 8,192 pixels a side, 24 megapixels and 8 MiB, at most 64 a
  document (a picture in a table cell is left out unread), served by the
  local scheme as the part's verified bytes;
  anything else keeps its place and alt text without a picture. Objects,
  charts and SmartArt, equations and embedded content become an omitted
  block the reader names. Insertions show and deletions do not; comments
  are not drawn; notes come last, cited as `[n]`, until the pages are full.
  At most 262,144 paragraphs and rows and 524,288 spans are read, a
  paragraph's words past 4,095 spans joining one plain span that is never
  a link. A template is kept to 128 bytes and a marker stops at 32.
- *Pages.* A page's text is its blocks' text apart by a blank line, a
  table's cells by a tab and its rows by a line feed; every run is a UTF-16
  range of it, so find, copy, links and an agent's text read one string.
  A block cut inside a word makes neither half an address written in the
  text, and a list marker the reader writes into a heading or a cell is
  never one; a named hyperlink cut the same way stays one link on both
  pages.
  Pages hold T6's bounds (8,192 bytes, 256 blocks, 2,048 runs, 20 links)
  and there are at most 256; the rest is said to be left out. The reader
  shows notices for tracked changes, comments, macros, omitted parts and
  truncation, each only when present.
- *T5 is unchanged.* Tables, pictures, omitted blocks and list depth and
  markers exist only on a DOCX page; a message and a long form still have
  none.
