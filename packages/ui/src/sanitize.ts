/**
 * The suite's one HTML sanitiser for rendered Markdown.
 *
 * Markdown from a workspace or an agent is not trusted input: a cloned
 * repo's README or a model's reply reaches `v-html`, and this runs inside
 * Tauri, where one injected `<script>` has the whole IPC surface. `marked`
 * passes raw HTML through by design, so its output is scrubbed before it is
 * mounted.
 *
 * An allow-list, not a deny-list (review 2026-12-08): the hand-written
 * deny-list let `<svg><animate attributeName="href" values="javascript:…">`
 * through, and every new browser feature is another hole in a list of what
 * to remove. DOMPurify keeps only known-safe elements, attributes and URL
 * schemes (and parses into an inert document, so nothing loads while it
 * cleans). On top of its defaults, `<style>` and `<form>` stay out as before:
 * a stylesheet restyles the whole app, a form posts somewhere.
 *
 * Extracted from QMarkdownPreview on 2026-10-29 when QuantPilot's chat
 * needed the same guarantee: one sanitiser, never two that drift.
 */
import DOMPurify from 'dompurify'

const OPTIONS = {
  FORBID_TAGS: ['style', 'form'],
}

export function sanitizeHtml(dirty: string): string {
  return DOMPurify.sanitize(dirty, OPTIONS)
}
