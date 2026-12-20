# FayMail dashboard design

The dashboard is a working tool. It looks familiar on purpose: a sidebar, plain tables and short forms. [PRODUCT.md](PRODUCT.md) records who it serves. The tokens and components live in [web/app.src.css](web/app.src.css), and the shared builders in [web/ui.js](web/ui.js).

## Color

Every token has a light and a dark value and follows the system setting. Tailwind's default palette is switched off, so only these names work.

| Token | Use |
|---|---|
| `canvas`, `side`, `raise`, `hover` | Page, sidebar, controls and hover surfaces |
| `line`, `field` | Dividers, and the stronger border on inputs |
| `ink`, `muted` | Main and secondary text |
| `accent`, `tint` | Links, the current item and focus rings |
| `fill` | The one primary button in a form, and meters |
| `good`, `warn`, `bad` and their tints | Status only |

Cobalt is the only accent. Status always has a word beside its color.

## Type and space

System fonts at 14px, with 13px for hints and table headings. Page titles are 20px and section titles 16px, both semibold. Monospace is for keys, secrets, URLs and DNS values. Sections are separated by space. Lines separate rows, not sections.

## Components

- **Buttons** — 32px high. One primary per form. Destructive actions use red text and ask for confirmation.
- **Tables** — On phones each row becomes a labelled block.
- **Forms** — Labels above, hints below, errors above the button in the form.
- **Secrets** — Shown once in a green notice with a copy button.
- **Toasts** — One at a time, for results that need no action.
- **Dialogs** — Only to confirm something that is hard to undo, and for the phone menu.

## Product page

Hosted mode shows a product page at `/`. It uses the dashboard's tokens and type at a larger scale: a hero with the sign-up form beside a real `curl` example, three steps about separate keys, a features grid and plan cards filled from `/v1/info`. No stock imagery and no invented numbers. The IMAP feature appears only when the server offers it.

## Writing

Name things the way users do. Say what happened and what to do next. Show uncertainty plainly: an unknown send says that it may have arrived. Never show a raw error code when a sentence exists in `ui.js`.
