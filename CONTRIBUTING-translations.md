# Translating tablex

tablex speaks English, Vietnamese and Simplified Chinese (简体中文, in beta). Pull requests that improve any of them
are welcome: a clearer word, a fixed typo, a text that reads stiffly, a missing translation. A new language is welcome
too; open an issue first so the name and the code can be agreed.

## Where the texts are

Every text of the app is a key in a file of [`apps/tablex-gpui/locales/`](apps/tablex-gpui/locales/), one file per
area (`grid.yml` is the data grid, `settings.yml` the Settings page, and so on). A key holds one text per language:

```yaml
_version: 2
grid:
  rows_other:
    en: "%{count} rows"
    vi: "%{count} dòng"
    zh-CN: "%{count} 行"
```

- `en` is the source and the fallback: a key with no text in another language shows its English one.
- `vi` is Vietnamese and `zh-CN` is Simplified Chinese.
- To improve a text, edit its line in the language you know. You do not need to touch the Rust code.
- Quote a text that has `: ` in it, starts with a symbol, or ends with `:`.

## Rules

- **Placeholders** (`%{name}`) are the values the app fills in. A text has exactly the same placeholders in every
  language, spelled the same; move them wherever the sentence needs them. A count that has no plural in your
  language still keeps its `%{s}` or `%{were}` placeholder, anywhere in the text: it is empty there.
- **Keep as they are:** tablex (always lowercase), SQL and command names, database and driver names (PostgreSQL,
  MongoDB, Redis...), file formats, units, keyboard names (Cmd, Ctrl, Esc), anything in backticks, and `\n`.
- **Use the glossary** in [`apps/tablex-gpui/locales/README.md`](apps/tablex-gpui/locales/README.md): one word for
  one idea (connection, schema, collection, agent...), in every file. If a new term comes up, add a row to it.
- Short and natural, in the tone of the native macOS and Windows apps; a button is a verb, not a sentence.
- Never put real hosts, addresses or names of companies in a text.

## Check your change

```sh
cargo nextest run -p tablex-gpui i18n
```

The test fails when a key has no text in a language, when the placeholders differ, when the app reads a key that does
not exist, or when no code reads a key any more. To see the result in the app, choose the language in
**Settings → Appearance → Language** (or from the language code at the right of the status bar).

## Pull request

One logical change per pull request, and say which language and which area. If a text looks wrong but you are not sure
of the better one, an issue with the key and your suggestion is enough.
