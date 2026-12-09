//! Cap'n Proto schema formatter.
//!
//! The strategy is intentionally conservative: we walk the tree-sitter parse, collect
//! leaf tokens, and decide the whitespace between each adjacent pair from a small ruleset
//! keyed on the token kinds plus the current brace depth. Token interiors are copied
//! verbatim, so identifiers / string literals / comment contents are never touched.
//!
//! Things we DO touch:
//! - indentation (computed from `{...}` nesting depth, 2 spaces per level),
//! - spacing around `:` (one space before, none after — Kenton's `id @0 :Id;` form),
//! - spacing around `=`, `,`, `(`, `)`, `.`, `;`, `$`, `[]`, `->`,
//! - blank-line conventions (one between top-level decls; collapse multi-blank runs),
//! - trailing whitespace (stripped on every line),
//! - final newline (always one).
//!
//! Things we DON'T touch in v1:
//! - the contents of comment paragraphs (no reflow / wrap / bullet detection),
//! - the contents of doc-comment paragraphs that exceed `max_width` (left as-is),
//! - alignment of `@N` ordinals,
//! - the contents of `# capnpfmt: off` / `# capnpfmt: on` regions (stage 6).
//!
//! Bails (returns `None`) on any parse error so we never reformat broken input.

use crate::config::FormatOptions;

const INDENT_UNIT: usize = 2;

/// One byte range in the original text that exceeded `max_width` after formatting and
/// couldn't be auto-wrapped. The server publishes these as Diagnostics so the user
/// notices them.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct LongLineWarning {
  /// 0-based line in the *formatted* output.
  pub line:  u32,
  /// Width (in chars) of the offending line.
  pub width: u32,
}

/// Formatter result: the new text plus any unwrappable long-line warnings.
#[derive(Debug)]
pub struct FormatOutput {
  pub text:     String,
  pub warnings: Vec<LongLineWarning>,
}

/// Formatter entry point. Returns `None` if the buffer can't be safely formatted
/// (parse errors). When the input is already canonical, the returned `text` equals the
/// input — callers should compare to decide whether to emit a `TextEdit`.
pub fn format_document(
  text: &str,
  opts: &FormatOptions,
) -> Option<FormatOutput> {
  let tree = parse(text)?;
  let root = tree.root_node();
  if root.has_error() {
    return None;
  }

  let tokens = collect_leaves(root, text);
  if tokens.is_empty() {
    return Some(FormatOutput {
      text:     text.to_string(),
      warnings: Vec::new(),
    });
  }
  let verbatim_regions = collect_verbatim_regions(&tokens);
  let normalised = format_with_verbatim(text, &tokens, &verbatim_regions)?;
  let (with_wraps, warnings) = enforce_width(&normalised, opts);
  Some(FormatOutput {
    text: with_wraps,
    warnings,
  })
}

/// Byte ranges in the source between matching `# capnpfmt: off` and `# capnpfmt: on`
/// comments — those bytes pass through unchanged. The marker comments themselves are
/// included in the verbatim range (so the user sees them in the output).
fn collect_verbatim_regions(tokens: &[Tok]) -> Vec<(usize, usize)> {
  let mut out = Vec::new();
  let mut open: Option<usize> = None;
  for tok in tokens {
    if tok.kind != "comment" {
      continue;
    }
    let body = tok.text.trim_start_matches('#').trim();
    if body == "capnpfmt: off" && open.is_none() {
      open = Some(tok.byte_start);
    } else if body == "capnpfmt: on" {
      if let Some(start) = open.take() {
        out.push((start, tok.byte_end));
      }
    }
  }
  out
}

fn format_with_verbatim(
  text: &str,
  tokens: &[Tok],
  verbatim: &[(usize, usize)],
) -> Option<String> {
  let mut out = String::with_capacity(text.len());
  let mut depth: i32 = 0;
  let mut paren_depth: i32 = 0;
  let mut just_emitted_newline = true;
  // Indent of the line currently being emitted. Updated whenever we emit a Newline.
  let mut current_line_indent: usize = 0;
  // Stack of line-indents captured at the moment each `(` / `[` was emitted. Used to
  // anchor soft-break continuation inside parens — items inside `(` written at
  // `anchor + INDENT_UNIT`, regardless of how nested the open paren itself was.
  let mut paren_anchors: Vec<usize> = Vec::new();
  // Parallel stack marking whether each open bracket is an `@[` ordinal range. Inside
  // one, ordinals pack tightly (`@[1,3]`, `@[3,5,7-9]`) with no spaces around `,`/`-`.
  let mut ordinal_stack: Vec<bool> = Vec::new();

  let mut i = 0;
  while i < tokens.len() {
    let tok = &tokens[i];

    // If this token is inside a verbatim region, copy the entire span (including any
    // intervening whitespace from the source) straight through, then advance past
    // every token contained in the region.
    if let Some(&(vstart, vend)) = verbatim
      .iter()
      .find(|&&(s, e)| tok.byte_start >= s && tok.byte_start < e)
    {
      // Ensure we're at a line boundary before pasting the verbatim block.
      if !just_emitted_newline {
        rstrip_line(&mut out);
        out.push('\n');
      }
      out.push_str(&text[vstart..vend]);
      // Skip every token that ends inside this region.
      while i < tokens.len() && tokens[i].byte_end <= vend {
        let kind = tokens[i].text.as_str();
        if kind == "{" {
          depth += 1;
        } else if kind == "}" {
          depth -= 1;
        }
        i += 1;
      }
      // The verbatim block contains its own newlines; reset state accordingly.
      just_emitted_newline = out.ends_with('\n');
      continue;
    }

    let prev = if i > 0 { Some(&tokens[i - 1]) } else { None };
    let depth_for_this = match tok.text.as_str() {
      "}" => (depth - 1).max(0),
      _ => depth,
    };

    let paren_anchor = paren_anchors.last().copied();
    let in_ordinal_range = ordinal_stack.last().copied().unwrap_or(false);
    let sep = separator(
      prev,
      tok,
      depth_for_this as usize,
      paren_depth,
      paren_anchor,
      in_ordinal_range,
    );
    match sep {
      Sep::None => {}
      Sep::Space => {
        if !just_emitted_newline {
          out.push(' ');
        }
      }
      Sep::Newline { blank, indent } => {
        if !just_emitted_newline {
          rstrip_line(&mut out);
          out.push('\n');
        }
        if blank {
          out.push('\n');
        }
        for _ in 0..indent {
          out.push(' ');
        }
        current_line_indent = indent;
      }
    }

    out.push_str(&tok.text);
    just_emitted_newline = false;

    match tok.text.as_str() {
      "{" => depth += 1,
      "}" => depth -= 1,
      "(" | "[" | "@[" => {
        paren_depth += 1;
        paren_anchors.push(current_line_indent);
        ordinal_stack.push(tok.text == "@[");
      }
      ")" | "]" => {
        paren_depth -= 1;
        paren_anchors.pop();
        ordinal_stack.pop();
      }
      _ => {}
    }
    i += 1;
  }

  rstrip_line(&mut out);
  if !out.ends_with('\n') {
    out.push('\n');
  }

  Some(out)
}

#[derive(Debug)]
struct Tok {
  /// The leaf node's `kind()`. For anonymous tokens this equals the literal text
  /// (e.g. `";"`); for named atomic nodes it's the kind name (`"comment"`,
  /// `"field_identifier"`, …).
  kind:              String,
  /// Raw source text covered by the leaf, copied verbatim.
  text:              String,
  /// Source byte range of the leaf — used to identify `# capnpfmt: off` regions.
  byte_start:        usize,
  byte_end:          usize,
  /// Whether the token sits at the very start of its source line (no non-whitespace
  /// chars before it on that line). Used to preserve "comment is on its own line".
  starts_line:       bool,
  /// True if the source had at least one blank line immediately before this token —
  /// i.e. between the prior token and this one, two or more `\n` separated only by
  /// whitespace. Lets us preserve user-intentional vertical grouping.
  blank_line_before: bool,
  /// True if the source had at least one `\n` between the prior token and this one
  /// (not necessarily blank). Used as a clang-format-style "soft break hint": when
  /// the user manually broke an annotation chain or generic arg list across lines,
  /// we keep it broken even when it would otherwise fit on one line.
  newline_before:    bool,
}

fn collect_leaves(root: tree_sitter::Node<'_>, src: &str) -> Vec<Tok> {
  let mut out = Vec::new();
  let bytes = src.as_bytes();
  walk(root, src, bytes, &mut out);
  out
}

fn walk(
  node: tree_sitter::Node<'_>,
  src: &str,
  bytes: &[u8],
  out: &mut Vec<Tok>,
) {
  // Treat any quoted/text-bearing wrapper as atomic — descending into them produces
  // separate `"` / `string_fragment` / `escape_sequence` leaves, and inserting
  // whitespace between those would corrupt the literal.
  if matches!(
    node.kind(),
    "string"
      | "concatenated_string"
      | "import_path"
      | "namespace"
      | "data"
      | "data_string"
      | "block_text"
  ) {
    let range = node.byte_range();
    let text = src[range.clone()].to_string();
    let starts_line = is_line_start(bytes, range.start);
    let blank_line_before = blank_line_before(bytes, range.start);
    let newline_before = newline_before(bytes, range.start);
    out.push(Tok {
      kind: node.kind().to_string(),
      text,
      byte_start: range.start,
      byte_end: range.end,
      starts_line,
      blank_line_before,
      newline_before,
    });
    return;
  }
  if node.child_count() == 0 {
    let range = node.byte_range();
    // Skip zero-length tokens (tree-sitter sometimes emits sentinel ERROR nodes; we
    // already bailed on those, but be defensive).
    if range.start >= range.end {
      return;
    }
    let text = src[range.clone()].to_string();
    let starts_line = is_line_start(bytes, range.start);
    let blank_line_before = blank_line_before(bytes, range.start);
    let newline_before = newline_before(bytes, range.start);
    out.push(Tok {
      kind: node.kind().to_string(),
      text,
      byte_start: range.start,
      byte_end: range.end,
      starts_line,
      blank_line_before,
      newline_before,
    });
    return;
  }
  let mut cur = node.walk();
  for c in node.children(&mut cur) {
    walk(c, src, bytes, out);
  }
}

/// True if the source between the prior non-whitespace byte and `pos` contains 2+
/// newlines. Indicates the user explicitly left a blank line.
fn blank_line_before(bytes: &[u8], pos: usize) -> bool {
  count_newlines_before(bytes, pos) >= 2
}

/// True if the source between the prior non-whitespace byte and `pos` contains at least
/// one `\n`. Used as a soft break hint.
fn newline_before(bytes: &[u8], pos: usize) -> bool {
  count_newlines_before(bytes, pos) >= 1
}

fn count_newlines_before(bytes: &[u8], pos: usize) -> usize {
  let mut n = 0;
  let mut i = pos;
  while i > 0 {
    match bytes[i - 1] {
      b'\n' => n += 1,
      b' ' | b'\t' | b'\r' => {}
      _ => return n,
    }
    i -= 1;
  }
  n
}

fn is_line_start(bytes: &[u8], pos: usize) -> bool {
  let mut i = pos;
  while i > 0 {
    match bytes[i - 1] {
      b'\n' => return true,
      b' ' | b'\t' => i -= 1,
      _ => return false,
    }
  }
  true
}

#[derive(Debug, Clone, Copy)]
enum Sep {
  None,
  Space,
  Newline { blank: bool, indent: usize },
}

/// Decide what whitespace separates `tok` from `prev`. `depth` is the indent depth that
/// applies to `tok` (closing `}` already has depth-1 here). `paren_depth` is the number
/// of open `(`/`[` we're inside, which affects spacing around `=` (kwarg form vs
/// statement-level assignment). `paren_anchor` is the leading indent of the line
/// containing the innermost open `(`/`[`, if any — anchors soft-break continuation
/// inside that bracket.
fn separator(
  prev: Option<&Tok>,
  tok: &Tok,
  depth: usize,
  paren_depth: i32,
  paren_anchor: Option<usize>,
  in_ordinal_range: bool,
) -> Sep {
  let prev = match prev {
    None => {
      return Sep::Newline {
        blank:  false,
        indent: depth * INDENT_UNIT,
      }
    }
    Some(p) => p,
  };
  let p = prev.text.as_str();
  let t = tok.text.as_str();

  // === Highest-priority rules: things that override generic punctuation handling ===

  // Soft-break preservation: if the user manually broke before this token in the
  // source AND it's a position where a break makes sense, keep it broken even when
  // the line would otherwise fit. Mirrors clang-format's "preserve user newlines"
  // philosophy.
  if tok.newline_before {
    if t == "$" && !matches!(p, ";" | "}") {
      // Annotation-chain continuation: hang one indent level beneath the current
      // statement depth. After `;` or `}` the `$` starts a new top-level
      // annotation statement, so the normal post-statement rule handles it.
      return Sep::Newline {
        blank:  tok.blank_line_before,
        indent: depth * INDENT_UNIT + INDENT_UNIT,
      };
    }
    if paren_depth > 0 && (p == "," || p == "(" || p == "[") {
      // Argument-list continuation: indent relative to the LINE that holds the
      // innermost open `(`/`[`, so nested brackets pile up correctly. Falls back
      // to the brace-depth-based indent if we somehow lost the anchor.
      let cont = paren_anchor
        .map(|a| a + INDENT_UNIT)
        .unwrap_or(depth * INDENT_UNIT + INDENT_UNIT);
      return Sep::Newline {
        blank:  false,
        indent: cont,
      };
    }
  }

  // Comments preserve their own-line vs trailing association, and their blank-line
  // separation from the previous token.
  if tok.kind == "comment" {
    if tok.starts_line {
      return Sep::Newline {
        blank:  tok.blank_line_before,
        indent: depth * INDENT_UNIT,
      };
    }
    return Sep::Space;
  }
  if prev.kind == "comment" {
    return Sep::Newline {
      blank:  tok.blank_line_before,
      indent: depth * INDENT_UNIT,
    };
  }

  // `;`, `,`, `)`, `]` never have a space before them.
  if matches!(t, ";" | "," | ")" | "]") {
    return Sep::None;
  }

  // After `;`, `{`, `}` we always start a new line. Insert a blank line iff the user
  // had one in the source — we don't auto-insert blanks (that decision is theirs).
  if matches!(p, ";" | "{" | "}") {
    return Sep::Newline {
      blank:  tok.blank_line_before,
      indent: depth * INDENT_UNIT,
    };
  }

  // === Ordinal-range packing: `@[1,3]`, `@[3,5,7-9]` — tight, no interior spaces ===

  // Nothing hugs the opening `@[` (mirrors the `(` / `[` rule below).
  if p == "@[" {
    return Sep::None;
  }
  if in_ordinal_range {
    // The range dash and the element separator both hug their neighbours so a range
    // reads as `3-9` / `1,3` rather than `3 - 9` / `1, 3`.
    if t == "-" || p == "-" || p == "," {
      return Sep::None;
    }
  }

  // === Operator and punctuation spacing ===

  // `:` — space before, none after (`name @N :Type`).
  if t == ":" {
    return Sep::Space;
  }
  if p == ":" {
    return Sep::None;
  }

  // `=` — outside parens this is `using/const/default = …`, with one space each side.
  // Inside parens it's the kwarg `name=value` form, no spaces (Kenton + user style).
  if t == "=" || p == "=" {
    return if paren_depth > 0 {
      Sep::None
    } else {
      Sep::Space
    };
  }

  // `->` — space on both sides. Checked before the paren rule so `-> (b :Int32)` and
  // `-> ()` keep their space.
  if t == "->" || p == "->" {
    return Sep::Space;
  }

  // `(` after an ordinal or unique id (`@0`, `@0!`, `@0x…`) — one space. The `@…` binds
  // to the name before it, not to the list that follows, so
  // `annotation foo @0x… (struct)` and `method @0 (params)` read correctly.
  if t == "(" && p.starts_with('@') {
    return Sep::Space;
  }

  // `.` and `(`, `[` — no space around (no space before `(` for calls/generics either).
  if matches!(t, "(" | "[" | ".") {
    return Sep::None;
  }
  if matches!(p, "(" | "[" | ".") {
    return Sep::None;
  }

  // After `,` — one space.
  if p == "," {
    return Sep::Space;
  }

  // `$Annotation` — no space between `$` and the following ident; space before `$`
  // (handled by default rule).
  if p == "$" {
    return Sep::None;
  }

  // Default: single space.
  Sep::Space
}

fn rstrip_line(out: &mut String) {
  while out.ends_with(' ') || out.ends_with('\t') {
    out.pop();
  }
}

/// Per-line width pass. Walks the formatted output line-by-line; when a line exceeds
/// `max_width`, attempts the wrappers in order:
///   1. trailing-comment relocation (`field;  # ...` -> push the `#` onto its own line),
///   2. break a long annotation chain at each `$Annotation(...)`,
///   3. break a long generic argument list inside its parens.
///
/// If none of those fit (or the line still exceeds the limit afterwards) and
/// `warn_long_lines` is on, a `LongLineWarning` is returned. The returned text uses the
/// (possibly wrapped) lines.
fn enforce_width(
  text: &str,
  opts: &FormatOptions,
) -> (String, Vec<LongLineWarning>) {
  let max = opts.max_width as usize;
  let mut warnings = Vec::new();
  let mut out_lines: Vec<String> = Vec::new();

  for raw_line in text.split('\n') {
    let chunks = wrap_line_recursive(raw_line, max);
    for l in &chunks {
      if l.chars().count() > max && opts.warn_long_lines {
        warnings.push(LongLineWarning {
          line:  (out_lines.len()
            + chunks.iter().position(|x| x == l).unwrap_or(0))
            as u32,
          width: l.chars().count() as u32,
        });
      }
    }
    out_lines.extend(chunks);
  }

  (out_lines.join("\n"), warnings)
}

/// Wrap a single source line down toward `max_width`, recursing into any wrapped chunk
/// that's still too wide. Each recursion tries the wrappers in priority order:
/// trailing-comment relocation, then annotation-chain split, then bracketed-args split.
/// Accepts any wrap that strictly improves the longest line width over the input.
/// Bounded by recursion depth to avoid pathological infinite loops on degenerate input.
fn wrap_line_recursive(line: &str, max: usize) -> Vec<String> {
  fn go(line: String, max: usize, depth_left: u32) -> Vec<String> {
    if line.chars().count() <= max || depth_left == 0 {
      return vec![line];
    }
    // Whole-line comment: never restructure, contents are user-authored prose. The
    // code wrappers would happily break on `(`/`,` in the comment text otherwise.
    if line.trim_start().starts_with('#') {
      return vec![line];
    }
    // Trailing-comment relocation always strictly improves; do it first.
    let mut chunks: Vec<String> =
      if let Some(split) = wrap_trailing_comment(&line, max) {
        split
      } else {
        vec![line]
      };
    // Then try the code-shape wrappers on the lead chunk.
    if chunks[0].chars().count() > max {
      let code = chunks[0].clone();
      let original_max = code.chars().count();
      let improvement = |w: &Vec<String>| {
        w.iter().map(|l| l.chars().count()).max().unwrap_or(0) < original_max
      };
      let wrapped = wrap_annotation_chain(&code, max)
        .filter(improvement)
        .or_else(|| wrap_generic_args(&code, max).filter(improvement));
      if let Some(w) = wrapped {
        let tail: Vec<String> = chunks.split_off(1);
        // Recurse into each wrapped sub-line — covers nested
        // `$Anno(name="x", fields=[…])` shapes where the inner array
        // needs further breaking.
        let mut recursive: Vec<String> = Vec::new();
        for c in w {
          recursive.extend(go(c, max, depth_left - 1));
        }
        chunks = recursive.into_iter().chain(tail).collect();
      }
    }
    chunks
  }
  go(line.to_string(), max, 8)
}

/// `    field @0 :Text;  # ...long comment...` -> two lines, comment on its own line at
/// the field's indent. Returns `Some(lines)` only if the line *has* a trailing inline
/// comment.
fn wrap_trailing_comment(line: &str, _max: usize) -> Option<Vec<String>> {
  let (code, comment) = split_trailing_comment(line)?;
  let indent = leading_indent(&code);
  let trimmed_code = code.trim_end();
  Some(vec![trimmed_code.to_string(), format!("{indent}{comment}")])
}

/// Try to break a long field declaration at each `$Annotation(...)`. The first line is
/// `<indent>field @N :Type` (no annotations), each subsequent line is
/// `<indent + 4>$Annotation(...)`. Returns None if the line doesn't look like a field
/// with annotations.
fn wrap_annotation_chain(line: &str, _max: usize) -> Option<Vec<String>> {
  let bytes = line.as_bytes();
  // Find each `$` that starts an annotation at top level (paren depth 0).
  let mut depth: i32 = 0;
  let mut splits: Vec<usize> = Vec::new();
  for (i, &b) in bytes.iter().enumerate() {
    match b {
      b'(' | b'[' | b'{' => depth += 1,
      b')' | b']' | b'}' => depth -= 1,
      b'$' if depth == 0 => splits.push(i),
      _ => {}
    }
  }
  if splits.is_empty() {
    return None;
  }
  let indent = leading_indent(line);
  let inner_indent = format!("{indent}{}", " ".repeat(INDENT_UNIT));
  let head = line[..splits[0]].trim_end().to_string();
  let mut out = vec![head];
  for w in 0..splits.len() {
    let start = splits[w];
    let end = splits.get(w + 1).copied().unwrap_or(line.len());
    let chunk = line[start..end].trim_end().to_string();
    out.push(format!("{inner_indent}{chunk}"));
  }
  Some(out)
}

/// Break a long generic instantiation inside the outermost `(...)`:
///   `field @0 :List(VeryLong, Other);`
/// becomes
///   ```text
///   field @0 :List(
///     VeryLong,
///     Other);
///   ```
/// (with continuation indent matching the column of the `(`). Returns None if there's
/// no outer paren on the line.
fn wrap_generic_args(line: &str, _max: usize) -> Option<Vec<String>> {
  wrap_bracketed(line, b'(', b')').or_else(|| wrap_bracketed(line, b'[', b']'))
}

/// Find the outermost `open..close` pair on the line that contains at least one
/// top-level (depth-0 inside that pair) comma, and break each element onto its own line.
fn wrap_bracketed(
  line: &str,
  open_byte: u8,
  close_byte: u8,
) -> Option<Vec<String>> {
  let bytes = line.as_bytes();
  let open = bytes.iter().position(|&b| b == open_byte)?;
  let mut depth: i32 = 0;
  let mut close: Option<usize> = None;
  for (i, &b) in bytes.iter().enumerate().skip(open) {
    if b == open_byte {
      depth += 1;
    } else if b == close_byte {
      depth -= 1;
      if depth == 0 {
        close = Some(i);
        break;
      }
    }
  }
  let close = close?;
  let inner = &line[open + 1..close];
  if !inner.contains(',') {
    // Single-arg generics don't gain anything from the break.
    return None;
  }
  // Split args at top-level commas only.
  let mut args: Vec<String> = Vec::new();
  let mut buf = String::new();
  let mut d: i32 = 0;
  for c in inner.chars() {
    match c {
      '(' | '[' | '{' => {
        d += 1;
        buf.push(c);
      }
      ')' | ']' | '}' => {
        d -= 1;
        buf.push(c);
      }
      ',' if d == 0 => {
        args.push(buf.trim().to_string());
        buf.clear();
      }
      _ => buf.push(c),
    }
  }
  let last = buf.trim().to_string();
  if !last.is_empty() {
    args.push(last);
  }
  if args.len() < 2 {
    return None;
  }

  let head = &line[..=open]; // up to and including '(' or '['
  let tail = &line[close..]; // closing bracket + rest of line
  let indent = leading_indent(line);
  let arg_indent = format!("{indent}{}", " ".repeat(INDENT_UNIT));
  let mut out = vec![head.trim_end().to_string()];
  for (i, arg) in args.iter().enumerate() {
    let suffix = if i + 1 < args.len() { "," } else { "" };
    out.push(format!("{arg_indent}{arg}{suffix}"));
  }
  out.push(format!("{indent}{tail}"));
  Some(out)
}

/// Returns `(code_part, "# comment...")` if the line has a trailing inline comment that
/// isn't the only non-whitespace thing on the line.
fn split_trailing_comment(line: &str) -> Option<(String, String)> {
  let bytes = line.as_bytes();
  // Find a `#` outside string literals (capnp strings are double-quoted).
  let mut in_string = false;
  let mut hash: Option<usize> = None;
  let mut i = 0;
  while i < bytes.len() {
    match bytes[i] {
      b'"' => in_string = !in_string,
      b'\\' if in_string => {
        i += 2;
        continue;
      }
      b'#' if !in_string => {
        hash = Some(i);
        break;
      }
      _ => {}
    }
    i += 1;
  }
  let h = hash?;
  let before = &line[..h];
  if before.trim().is_empty() {
    // Whole-line comment, not a trailing one.
    return None;
  }
  Some((before.to_string(), line[h..].to_string()))
}

fn leading_indent(line: &str) -> String {
  line
    .chars()
    .take_while(|c| *c == ' ' || *c == '\t')
    .collect()
}

fn parse(text: &str) -> Option<tree_sitter::Tree> {
  let mut parser = tree_sitter::Parser::new();
  parser.set_language(crate::grammar::language()).ok()?;
  parser.parse(text, None)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fmt(input: &str) -> Option<String> {
    format_document(input, &FormatOptions::default()).map(|o| o.text)
  }

  #[test]
  fn parse_errors_skip_format() {
    let src = "@0xeaf06436acd04fcd;\nstruct A { BROKEN_TOKEN!!! }\n";
    assert_eq!(fmt(src), None);
  }

  // Regression: an annotation whose value is a list of identifiers (e.g. enum
  // value names) used to trip a spurious parse error in the tree-sitter grammar,
  // so the formatter bailed and returned None even though the schema is
  // perfectly valid Cap'n Proto. A list of integer literals (`[1, 2]`) parsed
  // fine; only the identifier form `[one, two]` failed. The grammar now parses
  // both, so formatting must succeed and preserve the annotation list.
  // See tests/fixtures/annotations.capnp.
  #[test]
  fn annotation_list_of_identifiers_formats() {
    let src = concat!(
      "@0xc9214ea7eb78b970;\n",
      "enum E { one @0; two @1; }\n",
      "annotation listof(struct) :List(E);\n",
      "struct S $listof([one, two]) {\n",
      "  foo @0 :Text;\n",
      "}\n",
    );
    let out = fmt(src).expect("annotation-list schema should format, not bail");
    assert!(
      out.contains("$listof([one, two])"),
      "annotation list not preserved:\n{out}"
    );
  }

  // Regression: hex data literals (`0x"aabb"`) parse as a `data` node with separate
  // `data_hex` / `data_string` children; formatting the leaves independently inserted
  // a space and produced `0x "aabb"`. The `data` node must be copied atomically.
  #[test]
  fn hex_data_literal_preserved() {
    let src = concat!(
      "@0xeaf06436acd04fe9;\n",
      "const a :Data = 0x\"aabb ccdd\";\n",
      "struct S {\n",
      "  x @0 :UInt16 = 0xAAAA;\n",
      "  y @1 :Data = 0x\"00ff\";\n",
      "}\n",
    );
    assert_eq!(fmt(src).as_deref(), Some(src));
  }

  // Regression: a const reference prefixed with `.` (absolute scoping — resolve the
  // name from the file's top-level scope rather than the enclosing one) was only
  // accepted inside a struct-shorthand value, so `foo @0 :UInt64 = .someConst;` — which
  // `capnp compile` accepts happily — tripped a parse error and the formatter bailed.
  // The leading dot now belongs to the const identifier itself, so it works in every
  // const-value position.
  #[test]
  fn absolute_scoped_const_reference_formats() {
    let src = concat!(
      "@0x8418f7d75d78e978;\n",
      "const testConst :UInt64 = 1000;\n",
      "annotation ann(struct) :UInt64;\n",
      "struct Foo $ann(.testConst) {\n",
      "  foo @0 :UInt64 = .testConst;\n",
      "  bar @1 :List(UInt64) = [.testConst, 2];\n",
      "  baz @2 :Foo = (foo = .testConst);\n",
      "  qux @3 :UInt64 = .Outer.Inner.someConst;\n",
      "}\n",
    );
    let out =
      fmt(src).expect("absolute-scoped const refs should format, not bail");
    for expected in [
      "$ann(.testConst)",
      "foo @0 :UInt64 = .testConst;",
      "bar @1 :List(UInt64) = [.testConst, 2];",
      "baz @2 :Foo = (foo=.testConst);",
      "qux @3 :UInt64 = .Outer.Inner.someConst;",
    ] {
      assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
    }
  }

  #[test]
  fn final_newline_added() {
    let src = "@0xeaf06436acd04fce;\nstruct A {\n  foo @0 :Text;\n}";
    let out = fmt(src).expect("formatted");
    assert!(out.ends_with('\n'));
  }

  #[test]
  fn trailing_whitespace_stripped() {
    let src = "@0xeaf06436acd04fcf;   \nstruct A {\n  foo @0 :Text;   \n}\n";
    let out = fmt(src).expect("formatted");
    for (i, line) in out.lines().enumerate() {
      assert!(
        !line.ends_with(' ') && !line.ends_with('\t'),
        "line {} has trailing ws: {:?}",
        i + 1,
        line
      );
    }
  }

  #[test]
  fn colon_spacing_normalised() {
    // All three of these should normalise to `foo @0 :Text;`.
    let inputs = [
      "@0xeaf06436acd04fd0;\nstruct A { foo @0:Text; }\n",
      "@0xeaf06436acd04fd0;\nstruct A { foo @0 : Text; }\n",
      "@0xeaf06436acd04fd0;\nstruct A { foo @0 :  Text; }\n",
    ];
    for input in inputs {
      let out = fmt(input).expect("formatted");
      assert!(
        out.contains("foo @0 :Text;"),
        "got {out:?} for input {input:?}"
      );
    }
  }

  #[test]
  fn space_between_unique_id_and_annotation_targets() {
    // Reported by user: the id was glued to the target list, which read as if the
    // targets belonged to the id. Without an id there is no space (the targets bind
    // to the name), matching capnp's own c++.capnp.
    let src = "@0xeaf06436acd04fd1;\nannotation foo @0x9789034b5fb42d27(struct) :Text;\nannotation bar (struct) :Text;\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("annotation foo @0x9789034b5fb42d27 (struct) :Text;"),
      "id glued to targets:\n{out}"
    );
    assert!(
      out.contains("annotation bar(struct) :Text;"),
      "unexpected space after annotation name:\n{out}"
    );
  }

  #[test]
  fn method_ordinal_and_arrow_spacing() {
    let src = "@0xeaf06436acd04fd1;\ninterface I {\n  m @0(a :Int32) ->(b :Int32);\n  n @1!() -> ();\n}\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("m @0 (a :Int32) -> (b :Int32);"),
      "method spacing wrong:\n{out}"
    );
    assert!(
      out.contains("n @1! () -> ();"),
      "method spacing wrong:\n{out}"
    );
  }

  #[test]
  fn bad_indent_normalised() {
    let src = "@0xeaf06436acd04fd1;\nstruct A {\n        foo @0 :Text;\n}\n";
    let out = fmt(src).expect("formatted");
    // Field indented 2 spaces, not 8.
    assert!(out.contains("\n  foo @0 :Text;\n"), "got: {out}");
  }

  #[test]
  fn user_blank_lines_preserved() {
    let src = "@0xeaf06436acd04fd2;\nstruct A { foo @0 :Text; }\n\nstruct B { bar @0 :Text; }\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("}\n\nstruct B"),
      "user blank line not preserved:\n{out}"
    );
  }

  #[test]
  fn no_auto_blank_between_consecutive_decls() {
    // Two top-level decls on consecutive lines (no user blank): formatter must NOT
    // invent a blank.
    let src = "@0xeaf06436acd04fd2;\nstruct A { foo @0 :Text; }\nstruct B { bar @0 :Text; }\n";
    let out = fmt(src).expect("formatted");
    assert!(
      !out.contains("}\n\nstruct B"),
      "auto-inserted blank where source had none:\n{out}"
    );
    assert!(
      out.contains("}\nstruct B"),
      "structs not consecutive:\n{out}"
    );
  }

  #[test]
  fn consecutive_using_imports_stay_tight() {
    // Reported by user: two `using = import` declarations on the same line ended up
    // with a blank between them after formatting. Formatter must place them on
    // consecutive lines with no blank.
    let src = "@0xeaf06436acd04fdb;\nusing Types = import \"types.capnp\";using Json = import \"/capnp/compat/json.capnp\";\n";
    let out = fmt(src).expect("formatted");
    assert!(
            out.contains("using Types = import \"types.capnp\";\nusing Json = import \"/capnp/compat/json.capnp\";\n"),
            "consecutive imports not tight:\n{out}"
        );
  }

  #[test]
  fn import_path_is_atomic() {
    // Reported by user: import_path's contents were getting padded with spaces.
    let src =
      "@0xeaf06436acd04fdc;\nusing X = import \"/capnp/compat/json.capnp\";\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("import \"/capnp/compat/json.capnp\";"),
      "import path corrupted:\n{out}"
    );
  }

  #[test]
  fn long_annotation_chain_breaks_at_dollars() {
    let src = "@0xeaf06436acd04fd7;\nstruct A {\n  myReallyQuiteLongFieldName @0 :Text $Json.name(\"a_long_external_name\") $Anno.other(value=\"x\");\n}\n";
    // Use a tighter max so the chain definitely needs wrapping.
    let opts = FormatOptions {
      max_width: 80,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    // Continuation indent is one extra INDENT_UNIT (2 spaces) under the field's
    // depth=1 indent, so 4 spaces total.
    assert!(
      out
        .text
        .contains("\n    $Json.name(\"a_long_external_name\")\n"),
      "annotation 1 not wrapped:\n{}",
      out.text
    );
    assert!(
      out.text.contains("\n    $Anno.other(value=\"x\");\n"),
      "annotation 2 not wrapped:\n{}",
      out.text
    );
    assert!(
      out.warnings.is_empty(),
      "unexpected warnings: {:?}",
      out.warnings
    );
  }

  #[test]
  fn long_generic_args_break_inside_parens() {
    // Multi-arg generics require user-defined generic types — capnp's `List` is
    // single-arg. Use a 2-param user struct as the receiver.
    let src = "@0xeaf06436acd04fd8;\nstruct Pair(K, V) { key @0 :K; value @1 :V; }\nstruct A {\n  m @0 :Pair(SomeReallyQuiteLongType, AnotherSomewhatLongType);\n}\n";
    let opts = FormatOptions {
      max_width: 60,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    assert!(
      out.text.contains("Pair(\n"),
      "Pair not opened on its own line:\n{}",
      out.text
    );
    // depth=1 (inside `struct A`), continuation indent = 2+2 = 4 spaces.
    assert!(
      out.text.contains("    SomeReallyQuiteLongType,\n"),
      "first arg:\n{}",
      out.text
    );
    assert!(
      out.text.contains("    AnotherSomewhatLongType"),
      "last arg:\n{}",
      out.text
    );
  }

  #[test]
  fn unwrappable_long_line_emits_warning() {
    // A long line we can't break: a single field with a really long type name.
    let src = "@0xeaf06436acd04fd9;\nstruct A {\n  field @0 :SomeAbsolutelyEnormousTypeNameThatHasNoNaturalBreakPointAvailable;\n}\n";
    let opts = FormatOptions {
      max_width: 40,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    assert!(!out.warnings.is_empty(), "expected at least one warning");
  }

  #[test]
  fn inline_trailing_comment_moves_to_next_line_when_over_width() {
    let src = "@0xeaf06436acd04fda;\nstruct A {\n  foo @0 :Text;  # this is a long inline comment that pushes the line over the limit\n}\n";
    let opts = FormatOptions {
      max_width: 60,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    // Field stays on one line; comment got pushed to next line at the field's indent.
    assert!(
      out
        .text
        .contains("\n  foo @0 :Text;\n  # this is a long inline comment"),
      "comment not relocated:\n{}",
      out.text
    );
  }

  #[test]
  fn top_level_annotation_not_indented_after_semicolon() {
    let src = "@0xeaf06436acd04fe7;\n$namespace(\"test\");\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("\n$namespace(\"test\");\n"),
      "top-level annotation wrongly indented:\n{out}"
    );
  }

  #[test]
  fn top_level_annotation_not_indented_after_closing_brace() {
    let src = "@0xeaf06436acd04fe8;\nstruct Foo {\n  x @0 :Text;\n}\n\n$namespace(\"test\");\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("\n$namespace(\"test\");\n"),
      "top-level annotation wrongly indented after }}:\n{out}"
    );
  }

  #[test]
  fn soft_break_keeps_user_wrapped_annotation_chain() {
    // User wrote each $annotation on its own line. The formatter keeps it broken;
    // continuation indent is one INDENT_UNIT (2 spaces) deeper than the struct's depth=0.
    let src =
      "@0xeaf06436acd04fde;\nstruct Foo\n  $a()\n  $b() {\n  x @0 :Text;\n}\n";
    let out =
      format_document(src, &FormatOptions::default()).expect("formatted");
    assert!(
      out.text.contains("\nstruct Foo\n  $a()\n  $b() {\n"),
      "soft breaks lost:\n{}",
      out.text
    );
  }

  #[test]
  fn soft_break_keeps_user_wrapped_generic_args() {
    // Continuation indent for the inner args is 2+2 = 4 spaces.
    let src = "@0xeaf06436acd04fdf;\nstruct Pair(K, V) { key @0 :K; value @1 :V; }\nstruct A {\n  m @0 :Pair(\n    KeyType,\n    ValueType);\n}\n";
    let out =
      format_document(src, &FormatOptions::default()).expect("formatted");
    assert!(
      out.text.contains("Pair(\n    KeyType,\n    ValueType);"),
      "user-broken arg list collapsed:\n{}",
      out.text
    );
  }

  #[test]
  fn long_whole_line_comment_is_never_restructured() {
    // A single long doc-comment line containing parens/commas in its prose must
    // pass through verbatim — code wrappers must not touch comment text.
    let src = "@0xeaf06436acd04fe5;\nstruct A {\n  x @0 :Text;\n  # The unique identifier of the user within the IdP (NameID, or other identifier determined by # the IdentityProvider metadata), e.g.  \"1234567890\". This is used.\n}\n";
    let opts = FormatOptions {
      max_width: 80,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    // The long comment should be preserved on a single line.
    let comment_line = out
      .text
      .lines()
      .find(|l| l.trim_start().starts_with("# The unique"))
      .expect("comment line missing");
    assert!(
      comment_line.contains("(NameID, or other identifier"),
      "comment was broken at parens:\n{}",
      out.text
    );
    assert!(
      comment_line.contains("This is used."),
      "comment was truncated:\n{}",
      out.text
    );
  }

  #[test]
  fn long_line_wraps_recursively_into_inner_brackets() {
    let src = "@0xeaf06436acd04fe1;\nstruct IdentityProvider $key(name=\"foo\", fields=[\"first\", \"second\"]) $key(name=\"baz\", fields=[\"first\", \"second\", \"a\", \"really\", \"long\", \"list\", \"of\", \"fields\", \"that\", \"wraps\", \"over\", \"100\", \"characters\"]) $key(name=\"Bar\", fields=[\"first\", \"frist\"]) {\n  x @0 :Text;\n}\n";
    let opts = FormatOptions {
      max_width: 100,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    // depth=0, so $key indent = 2, $key( opens kwargs at 4, fields=[ items at 6.
    assert!(
      out.text.contains("\n      \"characters\""),
      "inner array not wrapped:\n{}",
      out.text
    );
    for (i, line) in out.text.lines().enumerate() {
      assert!(
        line.chars().count() <= 100,
        "line {i} over limit ({} chars): {line:?}",
        line.chars().count()
      );
    }
  }

  #[test]
  fn long_line_wraps_even_when_inner_chunk_remains_wide() {
    // Three annotations, middle one has a long array. We can't wrap the array's
    // contents in v1, but we still want the chain itself to break onto separate
    // lines — strict improvement over a single 200-char line.
    let src = "@0xeaf06436acd04fe0;\nstruct A $key(name=\"foo\", fields=[\"first\", \"second\"]) $key(name=\"baz\", fields=[\"a\", \"really\", \"long\", \"list\", \"of\", \"fields\", \"that\", \"wraps\", \"over\", \"100\", \"characters\"]) $key(name=\"Bar\", fields=[\"first\", \"frist\"]) {\n  x @0 :Text;\n}\n";
    let opts = FormatOptions {
      max_width: 100,
      ..FormatOptions::default()
    };
    let out = format_document(src, &opts).expect("formatted");
    // Each $key is on its own line at +4 indent, even if the middle one is still
    // over the limit.
    let lines_with_key: Vec<&str> = out
      .text
      .lines()
      .filter(|l| l.trim_start().starts_with("$key"))
      .collect();
    assert_eq!(
      lines_with_key.len(),
      3,
      "expected 3 broken-out $key lines, got:\n{}",
      out.text
    );
  }

  #[test]
  fn capnpfmt_off_block_is_preserved_verbatim() {
    let src = "@0xeaf06436acd04fd6;\nstruct A {\n# capnpfmt: off\n           foo @0:Text;     # this stays ugly\n     bar @1:UInt8;\n# capnpfmt: on\n  baz @2 :Bool;\n}\n";
    let out = fmt(src).expect("formatted");
    // The off-region content survives unchanged.
    assert!(
      out.contains("           foo @0:Text;     # this stays ugly\n"),
      "lost ugly foo:\n{out}"
    );
    assert!(
      out.contains("     bar @1:UInt8;\n"),
      "lost ugly bar:\n{out}"
    );
    // Outside the off-region, normal formatting applies.
    assert!(
      out.contains("\n  baz @2 :Bool;\n"),
      "baz wasn't normalised:\n{out}"
    );
  }

  #[test]
  fn top_level_annotation_string_preserved() {
    // Top-level annotations like `$namespace("capnp")` must not get spaces
    // inserted inside the string literal.
    let src = "@0xeaf06436acd04fe6;\n$namespace(\"capnp::annotations\");\n";

    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("$namespace(\"capnp::annotations\");"),
      "string literal corrupted:\n{out}"
    );
    // Idempotency: formatting twice should produce same result.
    let out2 = fmt(&out).expect("formatted second pass");
    assert_eq!(out, out2, "not idempotent:\npass1: {out}\npass2: {out2}");
  }

  #[test]
  fn comment_block_reindents_with_declaration() {
    let src = "@0xeaf06436acd04fd3;\nstruct A {\n        foo @0 :Text;\n        # doc line one\n        # doc line two\n        bar @1 :UInt8;\n}\n";
    let out = fmt(src).expect("formatted");
    assert!(
      out.contains("\n  foo @0 :Text;\n"),
      "field reindented?\n{out}"
    );
    assert!(
      out.contains("\n  # doc line one\n"),
      "comment reindented?\n{out}"
    );
    assert!(
      out.contains("\n  # doc line two\n"),
      "comment reindented?\n{out}"
    );
  }
}
