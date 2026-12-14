import React, { useState } from 'react';
import { getPluginLogo, getPluginName, isExternalPlugin } from '../../utils/plugin-icons';
import './order-platform-mark.css';

/** Only external platforms have a mark. Kiosk orders keep the neutral sheet. */
export function OrderPlatformMark({ platform }: { platform: string }) {
  const [failedUrl, setFailedUrl] = useState<string>();
  if (!isExternalPlugin(platform)) return null;

  const logo = getPluginLogo(platform);
  if (!logo || failedUrl === logo.url) {
    return <span className="order-platform-name">{getPluginName(platform)}</span>;
  }

  return (
    <span className="order-platform-mark" data-kind={logo.kind}>
      <img className="order-platform-light" src={logo.url} alt="" aria-hidden="true" />
      <img
        className="order-platform-logo"
        src={logo.url}
        alt={logo.label}
        draggable={false}
        onError={() => setFailedUrl(logo.url)}
      />
    </span>
  );
}
