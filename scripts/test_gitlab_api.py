#!/usr/bin/env python3
"""Unit tests for scripts/gitlab_api.py (no network)."""

import unittest

from gitlab_api import next_page_url, parse_remote_url, project_ref


class GitLabApiTests(unittest.TestCase):
    def test_remote_urls(self) -> None:
        for url in (
            "https://gitlab.com/johanproust/footnote.git",
            "https://oauth2:tok@gitlab.com/johanproust/footnote",
            "git@gitlab.com:johanproust/footnote.git",
            "ssh://git@gitlab.com/johanproust/footnote.git",
        ):
            self.assertEqual(parse_remote_url(url), "johanproust/footnote", url)
        self.assertIsNone(parse_remote_url("https://github.com/bobcat88/footnote.git"))

    def test_project_ref_encodes_slash(self) -> None:
        self.assertEqual(project_ref("johanproust/footnote"), "johanproust%2Ffootnote")

    def test_link_header_next(self) -> None:
        link = '<https://gitlab.com/api/v4/x?page=1>; rel="first", <https://gitlab.com/api/v4/x?page=2>; rel="next"'
        self.assertEqual(next_page_url(link), "https://gitlab.com/api/v4/x?page=2")
        self.assertIsNone(next_page_url('<https://gitlab.com/api/v4/x?page=1>; rel="first"'))
        self.assertIsNone(next_page_url(None))


if __name__ == "__main__":
    unittest.main()
