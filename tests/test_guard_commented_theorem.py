from proofmesh.guard import check_lean_source


def test_commented_theorem_does_not_satisfy_require_theorem():
    source = "/- nested /- note -/\ntheorem sample : True := by trivial\n-/"
    result = check_lean_source(source, require_theorem=True)
    assert not result.ok
    assert result.theorem_count == 0
    assert any("no theorem declaration" in err for err in result.errors)


def test_visible_theorem_after_comment_is_still_counted():
    source = "/- commented\ntheorem fake : True := by trivial\n-/\ntheorem real : True := by trivial\n"
    result = check_lean_source(source, require_theorem=True)
    assert result.ok
    assert result.theorem_count == 1
