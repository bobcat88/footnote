# The user wiki: source

This folder is the source of the project wiki (<https://gitlab.com/johanproust/footnote/-/wikis/home>). The wiki is a
copy: the release pipeline overwrites it with this folder at each release tag, so it always matches the latest release.
Edits made in the wiki's web editor, and files uploaded there, are lost at the next release; change the pages here,
through a merge request. Put images under `docs/assets/` and link them relatively.

This file is the authors' note and is not published.

## Rules (`scripts/check_wiki.py`)

- One page per file, `<Slug>.md`. `home.md` is the wiki's home and `_sidebar.md` its navigation.
- The required pages are listed in `REQUIRED` in the script; the sidebar links every page and nothing else.
- Link with ordinary relative paths: `Memory.md` for another page, `../OPERATIONS.md` for a repository file. The
  repository link check covers them, and publishing turns them into wiki links and links pinned to the release tag.
- Use inline links only, with a `"double-quoted"` title if any: the publisher does not rewrite reference definitions.
- A page that is not written yet carries `<!-- wiki:draft -->`. Pushes accept it; a release does not, nor a page with no
  `# ` title or under 60 words of body.
- Write for someone who has just installed Footnote: start with the task, use plain words, show only what has shipped,
  and use the same numbers as the `bench/` receipts, or none.

```bash
python scripts/check_wiki.py            # the structure rules (scripts/check.sh runs this)
python scripts/check_wiki.py --release  # what a release tag needs
python scripts/check_wiki.py build --ref v0.11.0 --base-url https://gitlab.com/johanproust/footnote --out ../wiki-preview
```
