use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Window {
    pub(super) range: Range<usize>,
    pub(super) bytes: usize,
}

/// Packs consecutive native tool specifications into compact JSON arrays.
/// An individual tool that exceeds the byte budget gets its own window.
pub(super) fn partition(costs: &[usize], max_aliases: usize, max_bytes: usize) -> Vec<Window> {
    if costs.is_empty() {
        return vec![Window {
            range: 0..0,
            bytes: 2,
        }];
    }

    let mut windows = Vec::new();
    let mut start = 0;
    while start < costs.len() {
        let mut end = start + 1;
        let mut bytes = costs[start].saturating_add(2);
        while end < costs.len() && end - start < max_aliases {
            let Some(candidate_bytes) = bytes
                .checked_add(1)
                .and_then(|bytes_with_comma| bytes_with_comma.checked_add(costs[end]))
            else {
                break;
            };
            if candidate_bytes > max_bytes {
                break;
            }
            bytes = candidate_bytes;
            end += 1;
        }
        windows.push(Window {
            range: start..end,
            bytes,
        });
        start = end;
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_alias_and_byte_limits() {
        assert_eq!(
            partition(&[2, 2, 2, 6, 2], 2, 10),
            [
                Window {
                    range: 0..2,
                    bytes: 7,
                },
                Window {
                    range: 2..3,
                    bytes: 4,
                },
                Window {
                    range: 3..4,
                    bytes: 8,
                },
                Window {
                    range: 4..5,
                    bytes: 4,
                },
            ],
        );
    }

    #[test]
    fn counts_brackets_commas_and_utf8_bytes() {
        let tools = [r#"{"name":"é"}"#, r#"{"name":"b"}"#, r#"{"name":"🦀"}"#];
        let costs = tools.map(str::len);
        let byte_limit = format!("[{},{}]", tools[0], tools[1]).len();

        let windows = partition(&costs, 3, byte_limit);
        assert_eq!(windows[0].range, 0..2);
        assert_eq!(windows[0].bytes, byte_limit);
        assert_eq!(windows[1].range, 2..3);
        assert_eq!(windows[1].bytes, format!("[{}]", tools[2]).len());
    }

    #[test]
    fn keeps_every_alias_past_sixty_four_windows() {
        let windows = partition(&[2; 65], 1, 100);
        assert_eq!(windows.len(), 65);
        for (index, window) in windows.iter().enumerate() {
            assert_eq!(window.range, index..index + 1);
            assert_eq!(window.bytes, 4);
        }
    }

    #[test]
    fn keeps_an_oversized_alias_on_its_own() {
        assert_eq!(
            partition(&[2, 18, 2, 2], 4, 7),
            [
                Window {
                    range: 0..1,
                    bytes: 4,
                },
                Window {
                    range: 1..2,
                    bytes: 20,
                },
                Window {
                    range: 2..4,
                    bytes: 7,
                },
            ],
        );
    }

    #[test]
    fn represents_empty_input_as_one_array() {
        assert_eq!(
            partition(&[], 1, 1),
            [Window {
                range: 0..0,
                bytes: 2,
            }],
        );
    }

    #[test]
    fn keeps_unrepresentable_byte_counts_from_overflowing() {
        assert_eq!(
            partition(&[usize::MAX, 2], 2, usize::MAX),
            [
                Window {
                    range: 0..1,
                    bytes: usize::MAX,
                },
                Window {
                    range: 1..2,
                    bytes: 4,
                },
            ],
        );
    }
}
