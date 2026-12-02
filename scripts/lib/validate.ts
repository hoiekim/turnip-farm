// Argument validation the maintainer scripts share with the farm's API
// (BACKEND_DESIGN.md §7.2, §7.3).

// Deterministic video_id: 64-char lowercase hex (master plan §1).
export const VIDEO_ID_RE = /^[0-9a-f]{64}$/;

export const isVideoId = (s: unknown): s is string =>
  typeof s === "string" && VIDEO_ID_RE.test(s);

/**
 * Label-name whitespace, shared with the app and the export SQL
 * (BACKEND_DESIGN.md §1.2.25): ASCII only, space plus \t \n \v \f \r.
 * Any other character, a no-break space included, is part of the name.
 */
export const ASCII_WHITESPACE_RUN = /[ \t\n\v\f\r]+/g;

/** Trims ASCII whitespace only (String.prototype.trim also strips Unicode spaces). */
export function trimAsciiWhitespace(s: string): string {
  return s.replace(/^[ \t\n\v\f\r]+|[ \t\n\v\f\r]+$/g, "");
}
