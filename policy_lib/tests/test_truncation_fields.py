from ascout_policy.schema import InFlightContent, ToolRecord


def test_tool_record_distinguishes_source_and_preview_truncation():
    record = ToolRecord._from_raw({
        'action_id': 'a', 'kind': 'tool', 'output_text': 'x',
        'source_truncated': False, 'preview_truncated': True, 'truncated': True,
    })
    assert record.source_truncated is False
    assert record.preview_truncated is True
    assert record.truncated is True


def test_tool_record_legacy_truncated_falls_back_to_source():
    record = ToolRecord._from_raw({'truncated': True})
    assert record.source_truncated is True
    assert record.preview_truncated is False
    assert record.truncated is True


def test_in_flight_content_legacy_truncated_falls_back_to_source():
    content = InFlightContent._from_raw({'thinking': '', 'text': '', 'toolcall': '', 'truncated': True})
    assert content.source_truncated is True
    assert content.preview_truncated is False
    assert content.truncated is True


def test_in_flight_content_preserves_legacy_positional_arguments():
    content = InFlightContent('thinking', 'text', 'toolcall', True)
    assert content.truncated is True
    assert content.source_truncated is False
    assert content.preview_truncated is False


def test_in_flight_content_combines_split_truncation_flags():
    content = InFlightContent._from_raw({'text': 'partial', 'preview_truncated': True})
    assert content.source_truncated is False
    assert content.preview_truncated is True
    assert content.truncated is True
