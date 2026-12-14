import { useQuery } from '@tanstack/react-query';
import { MessagesSquare, Video } from 'lucide-react';
import { useTranslation } from 'react-i18next';

import * as responseApi from '@/api/response';
import { ChromeButton } from '@/shell/chrome';
import { Tooltip, TooltipContent, TooltipTrigger } from '@/shell/ui/tooltip';

/**
 * The ways into a major incident's war room and meeting, as icons beside its title in a list. Each
 * opens in a new tab; an incident with neither shows nothing.
 */
export function RoomLinks({ warRoom, meetingUrl }: { warRoom?: { platform: string; url: string } | undefined; meetingUrl?: string | undefined }) {
  const { t } = useTranslation('alerts');

  if (!warRoom && !meetingUrl) return null;

  const links = [
    warRoom && {
      key: 'room',
      href: warRoom.url,
      label: t('major.war_room', { platform: t(`major.platforms.${warRoom.platform}`, { defaultValue: warRoom.platform }) }),
      Icon: MessagesSquare,
    },
    meetingUrl && { key: 'meeting', href: meetingUrl, label: t('major.meeting'), Icon: Video },
  ].filter((link): link is { key: string; href: string; label: string; Icon: typeof Video } => Boolean(link));

  return (
    <span data-incident-rooms className="inline-flex shrink-0 items-center gap-1">
      {links.map(({ key, href, label, Icon }) => (
        <Tooltip key={key}>
          <TooltipTrigger asChild>
            <a
              href={href}
              target="_blank"
              rel="noreferrer"
              aria-label={label}
              data-incident-room={key}
              onClick={(event) => event.stopPropagation()}
              className="inline-flex h-5 w-5 items-center justify-center rounded-sm text-tx-2 hover:bg-bg-2 hover:text-tx-0 focus-visible:bg-bg-2 focus-visible:text-tx-0"
            >
              <Icon aria-hidden="true" className="h-3.5 w-3.5" />
            </a>
          </TooltipTrigger>
          <TooltipContent>{label}</TooltipContent>
        </Tooltip>
      ))}
    </span>
  );
}

/**
 * The incident page's ways into its war room and meeting, as buttons in its head. Read from the
 * major incident's response, the same answer its section uses; an incident that is not major, or
 * whose group has no join link (DingTalk, WeCom), shows none.
 */
export function RoomButtons({ incidentId }: { incidentId: string }) {
  const { t } = useTranslation('alerts');
  const response = useQuery({
    queryKey: ['incident-response', incidentId],
    queryFn: () => responseApi.get(incidentId),
    retry: false,
  });
  const room = response.data?.response?.warRoom;
  const meeting = response.data?.response?.meetingUrl;
  const open = (url: string) => window.open(url, '_blank', 'noopener,noreferrer');

  return (
    <>
      {room?.url && (
        <ChromeButton data-open-war-room onClick={() => open(room.url)}>
          <MessagesSquare className="h-3.5 w-3.5" />
          {t('major.open_war_room')}
        </ChromeButton>
      )}
      {meeting && (
        <ChromeButton data-join-meeting onClick={() => open(meeting)}>
          <Video className="h-3.5 w-3.5" />
          {t('major.join_meeting')}
        </ChromeButton>
      )}
    </>
  );
}
