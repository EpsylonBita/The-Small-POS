import React, { memo } from 'react';
import '../../styles/workspace-glass.css';
import { useTheme } from '../../contexts/theme-context';

interface ContentContainerProps {
  children: React.ReactNode;
  className?: string;
  contentClassName?: string;
}

export const ContentContainer = memo<ContentContainerProps>(({
  children,
  className = '',
  contentClassName,
}) => {
  const { resolvedTheme } = useTheme();

  return (
    <div className="pos-workspace-inset flex-1 overflow-hidden relative">
      <div aria-hidden="true" className="pos-workspace-light" />
      <div data-theme={resolvedTheme} className={`pos-workspace-panel relative mx-auto h-full overflow-hidden ${className}`}>
        <div className={`relative h-full min-h-0 ${contentClassName ?? 'overflow-y-auto scrollbar-hide'}`}>
          {children}
        </div>
      </div>
    </div>
  );
});

ContentContainer.displayName = 'ContentContainer';

export default ContentContainer;
