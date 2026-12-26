/** 频道行入口：打开临时预览弹窗。 */

import { Icon } from '../icons';

export type PreviewRequest =
  | {
      kind: 'channel';
      gid: string;
      cid: string;
      name: string;
      mode?: string;
      groupName?: string;
      archived?: boolean;
    }
  | {
      kind: 'url';
      url: string;
      sourceId?: string;
      name: string;
      sourceName?: string;
    };

export function PreviewButton({
  request,
  onOpen,
  disabled = false,
  reason,
}: {
  request: PreviewRequest;
  onOpen: (request: PreviewRequest) => void;
  disabled?: boolean;
  reason?: string;
}) {
  const title = disabled ? (reason ?? '预览频道') : '预览频道';
  return (
    <button
      type="button"
      className="chip icon-only preview-trigger"
      title={title}
      aria-label={`预览频道：${request.name}`}
      disabled={disabled}
      onClick={(event) => {
        event.stopPropagation();
        if (!disabled) onOpen(request);
      }}
    >
      <Icon name="play" size={13} />
    </button>
  );
}
