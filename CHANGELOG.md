# Changelog

## 0.20.0

- Improved **long-document review** in this major update so you can edit a comment, scroll to the appendix and come back to the exact words you selected.
- Improved **page jumps** by keeping the review list in place, cutting the median wait **57% (126 ms to 55 ms)** in a Chromium test with 400 pages and 120 comments.
- Fixed page controls discarding a review when you picked a request button or chose an action without typing a comment.
- Fixed a memory leak in long PDFs that left 1,620 text fragments behind after 72 page jumps in our test, bringing that count to **zero**.
- Fixed overlapping highlights disappearing when you searched for the same words, closed Find or returned to a page.
- Improved recovery from an unreadable page by resuming the search for quotes there without rereading earlier pages.
- Fixed a temporary read error during a rebuild hiding highlights even when the quoted text was still there.
- Improved **split view** so two PDFs can load independently, each with its own memory allowance for decoding.
- Improved the active tab and keyboard focus indicators so you can see which pane will receive your next command.
- Improved the review card on small screens so you can scroll through a long quote with your comment, Save and Cancel still in reach.
- Added **Warp** and **STIX Two Text** for reading Markdown and **Intel One Mono** for code.
- Added live font samples in Settings so you can compare italics, numerals and lookalikes such as `0O` and `1Il`.
- Changed Weft, Sans, Heddle and Warp to the final **machine-made Type 0.5.0** fonts and refreshed 16 other families.
- Improved Markdown startup by loading syntax highlighting only for code with a language tag and starting the PDF worker only when you open a PDF.
- Fixed missing equation numbers and broken references when TeX comments or macro definitions surround an equation, even when a macro contains another equation.
- Fixed inline fractions pulling neighboring terms into the numerator or denominator.
- Fixed equations joining commands to the next letter, so `\alpha` followed by `x` still renders as αx.
- Fixed mismatched equation and matrix boundaries silently turning into a different formula.
- Added a brief check mark after a manual reload while keeping automatic refreshes quiet.
- Fixed old PDF rendering and Markdown caret errors staying on screen after a successful reload.
- Changed the renderer to **PDF.js 6.5.438** with sharper crops at high zoom and limits on memory used to decode large images.
- Improved PDF size reduction by checking how large compressed data will get before running the optimizer.
- Changed Windows setup to check whether the exact copy of pdf-next being updated or removed is running.
- Removed the unused PDF scripting engine and unused viewer icons from the app.

## 0.19.3

- Fixed a review staying open when you edited its comment before the file watcher noticed a change to the quoted text. Reviews stay open while the document is empty or still being written.
- Fixed races between starting a presentation with F5 and saving notes or changing reviews.
- Fixed reported vulnerabilities in Rust dependencies.

## 0.19.2

- Fixed the mouse wheel zooming the text on Linux and Windows when no key is held but the system reports Super (Meta) as held, as a shared-keyboard tool such as Deskflow can leave it. Ctrl+wheel zooms everywhere; ⌘+wheel zooms on macOS only.
- Fixed ⌘+wheel on macOS also walking the tabs or stepping a toolbar menu under the pointer; over those, a wheel turn with the zoom key held now does nothing, as with Ctrl.
- Fixed comments that were never closed automatically: one saved while the Review panel still showed an older version of the file, one whose edit was followed at once by `pdf-next reviews relocate`, and one reopened after pdf-next closed it. A reopened comment now quotes the text that replaced the original.
- Fixed a short quote counting as removed when only its spacing differed from the rendered text (`x = 5` and `x=5`).
- Fixed comments from an older `_review.json` without a file name staying hidden: the document opened beside it now takes them.
- Fixed the message that the text around the caret is gone being replaced by "Reloaded" after a file changed on disk.

- Fixed a dropped composition leaving its accent on the Markdown after a refused write: the rendered text is refreshed from the file instead, including in raw view, and a composition started in a link or code block while a write runs is now refused.
- Fixed an Edit box save overwriting a newer box after its write was refused: only the newest refused edit keeps its text in the box.
- Fixed the status line replacing a refusal with a later message: a refused write, a dropped composition and a dropped edit each keep their message.
## 0.19.1

- Fixed opening a file from a Linux file manager: the `.desktop` entry now passes the file (`%F`) and lists the PDF, image and Markdown types, so pdf-next appears under Open with.
- Added a signed pacman repository for Arch Linux and Omarchy: `sudo pacman -Syu pdf-next` after adding it as the README says. Each release reaches it with the apt repository.

## 0.19.0

- Fixed Markdown files opening raw: every file now opens rendered, whether it is new, opened from Open recent, reopened in a tab or restored with the session. Ctrl+U switches only the open file to raw.
- Changed the raw view to stay per tab and never be saved, so a restart shows the rendered page. A raw choice saved by an older version no longer forces raw.
- Added typing in the rendered Markdown view: a click puts a caret where you click, and typing, Space, Backspace and Delete change the `.md` itself. Typing over a selection replaces it. Math, code, links, tables and figures take no caret.
- Added Ctrl+Z for typed edits: a typed run is one undo step, and a pause of 0.6 seconds or a run of 200 characters starts a new step; each Backspace and each Delete is its own undo step.
- Added the Delete key to remove the selected text in the rendered Markdown view, with no right-click needed.
- Changed the right-click item that deleted at once to "Remove the selection from the file". Asking the agent to delete is unchanged.
- Added one inbox file per document, `<name>_review.txt` next to it, listing the open comments for the agent. The agent reads it, edits the source and asks in its terminal. pdf-next marks a Markdown comment done when its quoted text is edited or deleted.
- Changed comments to two statuses, open and done. The agent now reads the open comments of a document in one file read of the inbox file.
- Added a Done button to each open comment in the Review panel.
- Removed the question and reply flow and `pdf-next reviews ask`, which now exits with an error. Questions go in the agent's terminal.
- Changed the review store to a `.pdf-next/` folder. Old `_review.json` and `_review.agent.txt` stores are migrated, and the old files are removed only after the new store is written and read back.
- Removed the `.bak` and `.pre-v3.bak` backup files and the `_review.done` files. Undo stays in memory for the session.
- Fixed a presentation starting new writes: Delete over a selected passage removed it from the `.md`, and a figure resize, Undo, a queued write, an Edit box or a note box left open could also change it. Actions taken during a presentation do not start writes; a write already running when F5 is pressed may finish. Delete, Undo, trash and Reduce PDF are not offered in it.

## 0.18.2

- Fixed the mouse wheel turning "Check for changes" to Off. The wheel no longer steps that menu to Off.
- Added a ring on the Reload button when checking for changes is Off, so a saved Off is visible.
- Added a Reload button to the toolbar, next to Open. It does what `Ctrl+R` does.
- Fixed a false "Review data temporarily unavailable" error each time a file with no reviews reloaded
- Fixed the toolbar staying put after a click in the bar. It fades when you scroll or use the scrollbar, and keyboard focus still keeps it while you type or tab.

## 0.18.1

- Fixed long PDFs going blank after scrolling down and back up, until the file was reopened; pages now keep drawing however far you scroll

## 0.18.0

- Changed the toolbar to about ten controls: page view, Markdown type, panes, page mode, the watch interval, copy, print and Reduce PDF are now in a View menu, and docking, fit to content, full screen and Present in a Window menu laid out like the screen
- Added focus mode: the toolbar fades a couple of seconds into reading and comes back at the top edge, on Alt or on Tab; Settings or the palette turns it off
- Added full screen with F11, and presentation mode with F5: one page at a time fitted to the screen, stepped with the arrows, Space or a clicker; Esc puts everything back
- Added Ctrl+wheel (⌘+wheel on macOS) and trackpad pinch zoom around the point under the cursor, settling on Fit width and Fit page as you pass them; in Markdown it steps the text size and keeps the paragraph in place
- Changed `+`, `-` and the zoom menu to zoom around the middle of the view
- Added a remembered place for every file: a reopened PDF comes back to its page, spot and zoom, Markdown to its paragraph and a picture to its zoom, even after a restart
- Added the last eight files to the empty window, and "Open recent…" to the command palette
- Added an outline sidebar (`Ctrl+Shift+O`, or Outline in the View menu) with a PDF's outline or a Markdown file's headings, the current section marked, and a Pages tab of small page pictures
- Added Back and Forward (`Alt+←` / `Alt+→`, or the mouse's side buttons) after following a link, an outline entry, a find result or a page jump
- Added previews of internal links: resting on a link to an equation, figure, section, footnote or reference shows what it points to
- Added change marks to PDF rebuilds: the new words light up for a few seconds, ticks at the right edge show where they are until the next build, and `.` / `,` go to the next and previous change
- Changed Night and Sepia to keep the colours of figures and plots, so a blue line stays blue, and to look the same on Windows, macOS and Linux
- Added `Ctrl+Shift+M` (or a double click on an empty tab strip) to give the whole window to one pane, and `Ctrl+Alt+Shift+arrows` to move a pane's edge from the keyboard
- Added find matches in every pane on screen, not only the live one
- Added nine serif reading fonts (Literata, Merriweather, Source Serif 4, Libre Baskerville, Lora, EB Garamond, Crimson Pro, Newsreader, Spectral) and seven easy-to-read sans fonts (Atkinson Hyperlegible Next, Lexend, Inter, Source Sans 3, Geist, Manrope, Space Grotesk), grouped in the font menu; five of them adjust their letter shapes to the text size
- Removed the Monaspace Krypton and Radon fonts; a saved choice of either goes back to the default
- Removed the Ask and Add review toolbar buttons; their shortcuts, the review card and the right-click menu still do both
- Changed the update button to appear only when a newer version is found
- Added names to releases: 0.17 is Margin, 0.18 is Quiet
- Fixed a rebuild pulling the view back to the target of the last internal PDF link you followed
- Fixed closing a tab opening its neighbour at the closed file's zoom and scroll position

## 0.17.1

- Fixed split panes showing their tabs as plain text and no document: the pane layout's styles were blocked by the window's security policy since 0.16.4
- Fixed Night and Sepia leaving PDF pages white in webviews that ignore canvas filters, such as the one on Linux
- Added a website at machine-made.github.io/pdf-next
- Changed the README to open with what pdf-next is for, then a short tour

## 0.17.0

- Added live panes: a PDF shown beside the file you are working on reloads by itself when it is rebuilt, keeping its page, zoom and scroll; images in other panes reload too
- Added review marks in every pane, not only the one you are working in
- Added a word-by-word before/after to applied Markdown reviews in the Review panel, with Resolve and Reopen
- Added a note to Reopen: say what is still wrong and the review goes back to the agent with it in its comment
- Added agent questions: an agent can ask about a review with `pdf-next reviews ask` or the inbox line `rN ? <question>`; the question shows in the Review panel and on its highlight, and your answer goes back to the agent
- Added Question to the Review panel's status filter, and a count of open questions in its header
- Added a command palette (`Ctrl+K`, `⌘K` on macOS) that searches every action, setting and open file, shows each command's shortcut, and lists recent commands first; Settings has an entry for it too
- Added `pdf-next reviews next` to print the first open review with its Markdown source lines
- Added `pdf-next reviews add` to file reviews from scripts and agents
- Added `pdf-next reviews relocate` to find open Markdown reviews again after the file was edited without pdf-next
- Added `pdf-next reviews brief --since <revision>` to list only the reviews changed since then
- Added release notes that follow CHANGELOG.md, and an install check after each release (apt, the Windows installer and the macOS .dmg)
- Added browser, accessibility, real-app and property tests to CI, with startup and reload time budgets
- Changed the review card's Ask buttons to mean "rewrite the text so it answers this", not "answer in the done note"; the card says so
- Improved the agent view (`{stem}_review.agent.txt`, `reviews brief`): a shorter header, shorter quotes, and file names only when a store covers more than one file
- Improved switching panes: press and drag in another pane to make it live and select text there in one go
- Improved screen reader names for the review comment, reply and reopen fields, and Tab now reaches the review card's request buttons
- Fixed low-contrast grey text in the empty window and on coloured review rows, and hard-to-read review numbers in the dark theme
- Fixed Bold, Italic and the other format keys writing broken Markdown when the selection ran from one paragraph into the next
- Fixed a reload that failed showing "Reloaded" over its own error message
- Fixed Reopen adding its note twice when sent again after a failed save
- Fixed the Review panel slowing down with many applied reviews whose text is gone
- Fixed every `pdf-next reviews` command failing after a long non-English line in the done inbox
- Fixed a review store over 4 MB being saved and then unreadable; the save is now refused
- Fixed winget submission failures being unreadable; the cause now shows as an error annotation

## 0.16.5

- Fixed apt and winget not getting new releases since 0.16.2; they were skipped whenever Windows signing was not set up

## 0.16.4

- Added panes: `Ctrl+Shift+D` splits right, `Ctrl+Shift+E` splits down, each pane has its own tabs, and tabs drag to another pane, to an edge to split, or onto a tab strip to merge
- Added `Ctrl+Alt+arrows` to move between panes; the pane you click is live and the others keep a copy, with Markdown copies following their file
- Added the panes layout to the saved session; with one pane left the plain tab strip returns
- Added buttons to the review card (Ask, Change, Scope, Tone), saved in a new `requests` field and spelled out in `{stem}_review.agent.txt`
- Added the review action `request`, for reviews made only with buttons
- Added the five Monaspace faces (Neon, Argon, Xenon, Radon, Krypton) as Markdown fonts, and a Code font setting for code blocks, inline code and the raw view
- Added scroll-wheel stepping on toolbar and Settings menus; over the zoom menu and its buttons the wheel zooms
- Changed the font menu to groups: TeX, System, Monaspace, machine-made
- Changed the split view for two Markdown files into panes that take any file kind
- Fixed `Ctrl+U` with text selected switching to the raw view when the selection could not be underlined; it now says why instead
- Windows: tab dragging uses pointer events, since the window's file drop handler swallows HTML5 drops

## 0.16.3

- Added the review action Clarify, to explain a passage better with the same facts
- Changed `Delete` with the Review panel open to open the review box; Save makes the review

## 0.16.2

- Added direct Markdown editing from the review menu: bold, italic, underline, strikethrough, code and Edit text
- Added a split view for two Markdown files
- Added figure width handles that write `{width=N%}` into the file
- Improved direct edits: whole words only, dashes and underscores inside words, nested parentheses, one-line definitions
- Fixed figure widths in quoted attributes, with units, and with more than one image in a block
- Fixed session restore of the active tab and the split view file

## 0.16.1

- Added larger Markdown text sizes: 26, 28, 32, 36, 40 and 48 px
- Added the mouse wheel over the tab strip to switch tabs, wrapping at the ends

## 0.16.0

- Added `{stem}_review.agent.txt`, a short view of the open reviews for agents, and the `{stem}_review.done` inbox
- Added `pdf-next reviews brief`, `done` and `restore`
- Added review actions Polish, Shorten, Expand, Check, Bold, Italic and Delete, and direct edits to Markdown
- Added Markdown figures with captions, numbering, sizes and Settings
- Added the machine-made fonts Weft, Sans and Heddle, Settings (`Ctrl+,`) and About
- Added undo for a removed review (`Ctrl+Z`)
- Changed the name to "pdf-next by machine-made"
- Fixed review marks moving off their text while an agent edits the file
- Fixed the review box not closing from anywhere; Esc, × and Cancel now close it
- Fixed a reworded quote at the end of a paragraph not being found

## 0.15.1

- Added Markdown math with math-core, local images, colour for fenced code, find, and page view (continuous, single page, two pages)
- Added Markdown reviews: located by surrounding text, flagged when made on an older version, Reattach, and the reviews CLI for Markdown
- Added a page view menu for PDF: single page or two pages
- Added Markdown font, text size and column width menus, and links for headings and bare web addresses
- Changed the Windows installer to include the WebView2 bootstrapper instead of downloading it
- Fixed an equation that failed to convert closing the window
- Fixed Markdown images on network shares being read; they are now refused
- Windows: bundles are scanned with Defender before a release is shown

## 0.14.5

- Added web links in a PDF, opened in the system browser
- Fixed a fit-width page not rendering whole on 4K screens
- Fixed text selection for copying outside review mode
- Fixed `mailto:` links in documents being followed

## 0.14.4

- Added the `Delete` key to move the file on screen to the trash, asking first where there is no trash
- Changed stepping through a folder to fill the window with each figure

## 0.14.3

- Fixed an opened figure larger than the screen not fitting its window

## 0.14.2

- Fixed a figure larger than the screen opening at 100% instead of whole

## 0.14.1

- Fixed comment edits made while a save was running being lost
- Fixed PDF quotes that cross a split in the PDF.js text not being found
- Fixed a PDF quote matching inside a longer word

## 0.14.0

- Added PDF review actions (Improve, Delete selection), 16 colours, stable review IDs, and filters by action and status
- Added review status from open to applied to resolved; applied PDF requests need a successful build
- Added `pdf-next reviews list` and `update` for agents, with revision checks and a dry run
- Added optional SyncTeX source hints
- Fixed false comment-save conflicts and wrong matches of repeated text

## 0.13.2

- Improved PDF rendering on high-density displays with PDF.js 6.3

## 0.13.1

- Fixed blurred PDF pages after moving the window between displays with different scaling
- Fixed unsaved review notes being lost on reload
- Fixed review saves on Windows with an atomic rename

## 0.13.0

- Added Reduce PDF, which writes a smaller `name_reduced.pdf`
- Fixed reinstalling over a pinned Windows install

## 0.12.2

- Added live reload of the review JSON, Enter to comment, and a review text size

## 0.12.1

- Added a one-click Windows setup, copy path, and commenting on the selection

## 0.12.0

- Added review numbers (1.1, 1.2), and adding a review from the selection
- Fixed the review panel changing the typeface

## 0.11.0

- Added the Review panel, a review file per document, and marks you can come back to

## 0.10.0

- Added Ask and Notes, written as one record in `_review.json`

## 0.9.3

- Windows: fixed finding a previous install after the publisher changed

## 0.9.2

- macOS: fixed a Finder drop that only carries a file URL

## 0.9.1

- Added Homebrew and apt packages, and winget manifests
- Changed releases to stay drafts until their bundles open a document in CI

## 0.9.0

- Added opening at a page or at a figure from the command line

## 0.8.0

- Added typeset equations, and links that go somewhere

## 0.7.2

- Fixed scanned pages not showing

## 0.7.1

- Added a notice at launch when a newer version exists

## 0.7.0

- Added rotating an image

## 0.6.2

- Added printing through the system's own dialog

## 0.6.1

- Changed every dock position to fit the width

## 0.6.0

- Added Markdown files, five-way docking, and a command line other programs can use

## 0.5.1

- Fixed leaving a page mode

## 0.5.0

- Added fitting the window to the content, and tabs that keep only the shown file in memory

## 0.4.0

- Added stepping through a folder of images with the arrow keys

## 0.3.1

- Added command-line flags for appearance, docking and the watch interval

## 0.3.0

- Fixed a memory leak of about 77 MB per reload
- Improved security hardening

## 0.2.1

- Changed docking to a toggle: fit width when docked, auto fit when not

## 0.2.0

- Added a small empty window, an exact fit, remembered sizes and a reload interval

## 0.1.1

- Added fitting the window to the document and docking to the left half

## 0.1.0

- Added pdf-next: a small PDF and PNG viewer that reloads within a second when the file changes
