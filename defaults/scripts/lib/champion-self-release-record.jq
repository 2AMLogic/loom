# Read a complete comment with jq -Rse. Calibration uses Rust str::lines
# (LF/CRLF), trim and split_whitespace (Unicode White_Space).
def number: "[+]?(?:[0-9]+(?:\\.[0-9]*)?|\\.[0-9]+)(?:[eE][+-]?[0-9]+)?";
def clears_threshold:
  capture("\\A\\s*(?<score>\(number))\\s+\\(threshold\\s+(?<threshold>\(number))\\)\\z")
  # Use floating-point values, as self_release_clears and calibration do.
  | (.score | tonumber + 0) as $score
  | (.threshold | tonumber + 0) as $threshold
  | 0 < $threshold and $threshold < 1 and $threshold <= $score and $score <= 1;

split("\n") | map(gsub("\\A\\s+|\\s+\\z"; ""))
| any(.[]; . == "<!-- champion:merge-risk-self-release -->") as $marker
| if $self_release == "true" then
    "- **Confidence**:" as $prefix
    | $marker and ((first(.[] | select(startswith($prefix)))
                    | ltrimstr($prefix) | clears_threshold) // false)
  else
    $marker | not
  end
