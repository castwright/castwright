"""MkDocs hook: a relative link that leaves docs/, or lands on something the site doesn't
publish (raw benchmark data, the plugin API licence), goes to the file on GitHub instead."""

import posixpath
import re

REPO = "https://github.com/castwright/castwright"
# Paths under docs/ that exist in the repo but not on the site (see exclude_docs).
NOT_PUBLISHED = ("benchmarks/data/", "LICENSE-plugin-api")
LINK = re.compile(r"(\]\()([^)\s#]+)((?:#[^)\s]*)?\))")


def _rewrite(page_dir: str, target: str) -> str | None:
    if re.match(r"^[a-z][a-z0-9+.-]*:", target) or target.startswith("/"):
        return None  # absolute URL or site-absolute path
    path = posixpath.normpath(posixpath.join(page_dir, target))
    if path.startswith("../"):
        repo_path = path[3:]
    elif path.startswith(NOT_PUBLISHED) or path in NOT_PUBLISHED:
        repo_path = "docs/" + path
    else:
        return None
    kind = "tree" if target.endswith("/") else "blob"
    return f"{REPO}/{kind}/main/{repo_path}" + ("/" if target.endswith("/") else "")


def on_page_markdown(markdown, page, **kwargs):
    page_dir = posixpath.dirname(page.file.src_uri)

    def sub(m):
        new = _rewrite(page_dir, m.group(2))
        return m.group(1) + (new or m.group(2)) + m.group(3)

    return LINK.sub(sub, markdown)
