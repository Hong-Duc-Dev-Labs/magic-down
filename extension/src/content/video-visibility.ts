export interface VideoVisibilityStyle {
  display: string;
  visibility: string;
  opacity: string;
}

/** Rejects videos hidden by CSS so ads/previews are not offered for download. */
export function isHiddenVideoStyle(style: VideoVisibilityStyle): boolean {
  return style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0;
}
