"""Release preflight output and error-response contracts."""

import pytest

from ci.release_resolution import resolve_release


def resolve(**kwargs):
    options = dict(version="1.2.3", ref_type="branch", ref_name="main",
                   event_name="workflow_dispatch", raw_tag="", sha="selected-sha",
                   tag_exists=lambda tag: False, release_body=lambda tag: "")
    options.update(kwargs)
    return resolve_release(**options)


@pytest.mark.parametrize("body,exists", [
    ('{"message":"Not Found","status":"404"}', "false"),
    ("<html>rate limited</html>", "false"),
    ("", "false"),
    ('{"published_at":"2026-11-01T00:00:00Z"}', "true"),
    ('{"published_at":null}', "false"),
    ('{"message":"Not Found","published_at":"ignored"}', "false"),
    ("[]", "false"), ("null", "false"),
])
def test_release_responses(body, exists):
    assert resolve(release_body=lambda tag: body) == {
        "checkout_ref": "selected-sha", "release_tag": "1.2.3",
        "version": "1.2.3", "github_release_exists": exists,
    }


def test_mismatch_fails_before_release_lookup():
    def unexpected(tag):
        pytest.fail("must reject mismatch before querying releases")
    with pytest.raises(ValueError, match="does not match workspace version"):
        resolve(raw_tag="v9.9.9", release_body=unexpected)


@pytest.mark.parametrize("options,tag,checkout", [
    ({"ref_type": "tag", "ref_name": "refs/tags/v1.2.3"}, "v1.2.3", "v1.2.3"),
    ({"raw_tag": "refs/tags/v1.2.3"}, "v1.2.3", "selected-sha"),
    ({"raw_tag": "v1.2.3", "tag_exists": lambda tag: True}, "v1.2.3", "v1.2.3"),
    ({"tag_exists": lambda tag: True}, "1.2.3", "selected-sha"),
    ({"event_name": "push", "tag_exists": lambda tag: True}, "1.2.3", "1.2.3"),
    ({"event_name": "push", "tag_exists": lambda tag: tag.startswith("v")}, "v1.2.3", "v1.2.3"),
    ({"event_name": "push"}, "1.2.3", "selected-sha"),
])
def test_ref_selection(options, tag, checkout):
    outputs = resolve(**options)
    assert outputs["release_tag"] == tag
    assert outputs["checkout_ref"] == checkout


def test_candidates_continue_after_invalid_response_and_are_deduplicated():
    queried = []
    def body(tag):
        queried.append(tag)
        return "invalid" if tag == "1.2.3" else '{"published_at":"today"}'
    assert resolve(release_body=body)["github_release_exists"] == "true"
    assert queried == ["1.2.3", "v1.2.3"]
