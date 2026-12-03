# Read a complete comment with jq -Rse. Calibration uses Rust str::lines
# (LF/CRLF), trim and split_whitespace (Unicode White_Space).
def number: "[+]?(?:[0-9]+(?:\\.[0-9]*)?|\\.[0-9]+)(?:[eE][+-]?[0-9]+)?";
def clears_threshold:
  capture("\\A\\s*(?<score>\(number))\\s+\\(threshold\\s+(?<threshold>\(number))\\)\\z")
  # Use floating-point values, as self_release_clears and calibration do.
  | (.score | tonumber + 0) as $score
  | (.threshold | tonumber + 0) as $threshold
  | 0 < $threshold and $threshold < 1 and $threshold <= $score and $score <= 1;

def release_record:
  "- **Confidence**:" as $prefix
  | split("\n") | map(gsub("\\A\\s+|\\s+\\z"; ""))
  | {marker: any(.[]; . == "<!-- champion:merge-risk-self-release -->"),
     confidence: (first(.[] | select(startswith($prefix)) | ltrimstr($prefix)) // "")};

def complete: .marker and ((.confidence | clears_threshold) // false);

def can_post($self_release; $block):
  release_record
  | if $self_release == "true" then
      ($block | release_record) as $current
      | ($current | complete) and .marker and (.confidence == $current.confidence)
    else
      .marker | not
    end;
