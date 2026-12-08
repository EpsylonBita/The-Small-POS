/**
 * ZoneValidationAlert
 *
 * Alert component for delivery zone validation feedback
 * Displays validation results, zone information, and override options
 */

import React, { useState } from 'react';
import { AlertTriangle, CheckCircle, Info, XCircle } from 'lucide-react';
import type { DeliveryBoundaryValidationResponse } from '../../../shared/types/delivery-validation';
import { useTheme } from '../../contexts/theme-context';
import { formatCurrency } from '../../utils/format';

interface ZoneValidationAlertProps {
  validationResult: DeliveryBoundaryValidationResponse;
  onOverride?: () => void;
  onChangeAddress?: () => void;
  onSwitchToPickup?: () => void;
  className?: string;
}

export const ZoneValidationAlert: React.FC<ZoneValidationAlertProps> = ({
  validationResult,
  onOverride,
  onChangeAddress,
  onSwitchToPickup,
  className = ''
}) => {
  const { resolvedTheme } = useTheme();
  const [showOverrideForm, setShowOverrideForm] = useState(false);

  // Theme colors based on resolvedTheme
  const themeColors = {
    text: resolvedTheme === 'dark' ? '#e5e7eb' : '#1f2937',
    textSecondary: resolvedTheme === 'dark' ? '#9ca3af' : '#6b7280',
    border: resolvedTheme === 'dark' ? '#374151' : '#d1d5db',
    primary: '#facc15',
    warning: resolvedTheme === 'dark' ? '#facc15' : '#18181b'
  };

  // Determine alert state from validation result
  const getAlertState = () => {
    if (validationResult.deliveryAvailable && validationResult.zone) {
      return 'success';
    }
    if (!validationResult.deliveryAvailable && validationResult.uiState?.requiresManagerApproval) {
      return 'warning';
    }
    if (validationResult.uiState?.indicator === 'error' || (!validationResult.success && validationResult.reason)) {
      return 'error';
    }
    return 'info';
  };

  const alertState = getAlertState();

  // Get colors based on state
  const getColors = () => {
    switch (alertState) {
      case 'success':
        // Wave ΣΤ2: the kit notice tints (solid, AA in both themes).
        return {
          bg: 'var(--pos-s-ok-bg)',
          border: 'var(--pos-s-ok)',
          text: 'var(--pos-s-ok)',
          icon: CheckCircle
        };
      case 'warning':
        return {
          bg: 'var(--pos-s-warn-bg)',
          border: 'var(--pos-s-warn)',
          text: 'var(--pos-s-warn)',
          icon: AlertTriangle
        };
      case 'error':
        return {
          bg: 'var(--pos-s-bad-bg)',
          border: 'var(--pos-s-bad)',
          text: 'var(--pos-s-bad)',
          icon: XCircle
        };
      default:
        return {
          bg: 'var(--pos-s-surface-2)',
          border: 'var(--pos-s-border)',
          text: 'var(--pos-s-muted)',
          icon: Info
        };
    }
  };

  const colors = getColors();
  const Icon = colors.icon;

  // Format delivery time
  const formatDeliveryTime = (zone: NonNullable<typeof validationResult.zone>) => {
    if (zone.estimatedTime) {
      return `${zone.estimatedTime.min}-${zone.estimatedTime.max} min`;
    }
    return 'N/A';
  };


  return (
    <div
      className={className}
      style={{
        backgroundColor: colors.bg,
        border: `2px solid ${colors.border}`,
        borderRadius: '12px',
        padding: '16px',
        marginBottom: '16px',
        backdropFilter: 'blur(10px)'
      }}
    >
      {/* Header */}
      <div style={{ display: 'flex', alignItems: 'center', marginBottom: '12px' }}>
        <Icon
          className="w-5 h-5"
          aria-hidden="true"
          style={{ color: colors.text, marginRight: '12px' }}
        />
        <h3
          style={{
            margin: 0,
            fontSize: '18px',
            fontWeight: 600,
            color: themeColors.text
          }}
        >
          {validationResult.message || 'Delivery Validation'}
        </h3>
      </div>

      {/* Success State - Zone Info */}
      {alertState === 'success' && validationResult.zone && (
        <div style={{ marginBottom: '12px' }}>
          {/* Zone Name Badge */}
          <div
            style={{
              display: 'inline-block',
              backgroundColor: colors.border,
              color: '#ffffff',
              padding: '6px 12px',
              borderRadius: '6px',
              fontSize: '14px',
              fontWeight: 600,
              marginBottom: '12px'
            }}
          >
            {validationResult.zone.name}
          </div>

          {/* Zone Details */}
          <div
            style={{
              display: 'grid',
              gridTemplateColumns: 'repeat(3, 1fr)',
              gap: '12px',
              marginTop: '12px'
            }}
          >
            <div>
              <div
                style={{
                  fontSize: '12px',
                  color: themeColors.textSecondary,
                  marginBottom: '4px'
                }}
              >
                Delivery Fee
              </div>
              <div
                style={{
                  fontSize: '16px',
                  fontWeight: 600,
                  color: themeColors.text
                }}
              >
                {formatCurrency(validationResult.zone.deliveryFee)}
              </div>
            </div>

            <div>
              <div
                style={{
                  fontSize: '12px',
                  color: themeColors.textSecondary,
                  marginBottom: '4px'
                }}
              >
                Estimated Time
              </div>
              <div
                style={{
                  fontSize: '16px',
                  fontWeight: 600,
                  color: themeColors.text
                }}
              >
                {formatDeliveryTime(validationResult.zone)}
              </div>
            </div>

            {validationResult.zone.minimumOrderAmount > 0 && (
              <div>
                <div
                  style={{
                    fontSize: '12px',
                    color: themeColors.textSecondary,
                    marginBottom: '4px'
                  }}
                >
                  Minimum Order
                </div>
                <div
                  style={{
                    fontSize: '16px',
                    fontWeight: 600,
                    color: themeColors.text
                  }}
                >
                  {formatCurrency(validationResult.zone.minimumOrderAmount)}
                </div>
              </div>
            )}
          </div>
        </div>
      )}

      {/* Out-of-Zone State - Warning */}
      {alertState === 'warning' && (
        <div style={{ marginBottom: '12px' }}>
          <p
            style={{
              margin: '0 0 12px 0',
              fontSize: '14px',
              color: themeColors.text
            }}
          >
            {validationResult.message || 'Address is outside our delivery area'}
          </p>

          {/* Show nearest zone if available */}
          {validationResult.alternatives?.nearestZone && (
            <div
              style={{
                backgroundColor: 'rgba(0, 0, 0, 0.05)',
                padding: '12px',
                borderRadius: '8px',
                marginBottom: '12px'
              }}
            >
              <div
                style={{
                  fontSize: '12px',
                  color: themeColors.textSecondary,
                  marginBottom: '4px'
                }}
              >
                Nearest Delivery Zone
              </div>
              <div style={{ fontSize: '14px', color: themeColors.text }}>
                <strong>{validationResult.alternatives.nearestZone.name}</strong>
                {' - '}
                {(validationResult.alternatives.nearestZone.distance / 1000).toFixed(1)} km away
              </div>
            </div>
          )}

          {/* Alternative Options */}
          <div style={{ display: 'flex', gap: '8px', flexWrap: 'wrap' }}>
            {onOverride && (
              <button
                onClick={() => setShowOverrideForm(true)}
                style={{
                  backgroundColor: colors.border,
                  color: '#18181b',
                  border: 'none',
                  padding: '10px 16px',
                  borderRadius: '8px',
                  fontSize: '14px',
                  fontWeight: 600,
                  cursor: 'pointer',
                  transition: 'opacity 0.2s'
                }}
              >
                Request Override
              </button>
            )}

            {onChangeAddress && (
              <button
                onClick={onChangeAddress}
                style={{
                  backgroundColor: 'transparent',
                  color: themeColors.text,
                  border: `2px solid ${themeColors.border}`,
                  padding: '10px 16px',
                  borderRadius: '8px',
                  fontSize: '14px',
                  fontWeight: 600,
                  cursor: 'pointer'
                }}
              >
                Choose Different Address
              </button>
            )}

            {onSwitchToPickup && validationResult.alternatives?.pickup && (
              <button
                onClick={onSwitchToPickup}
                style={{
                  backgroundColor: 'transparent',
                  color: themeColors.text,
                  border: `2px solid ${themeColors.border}`,
                  padding: '10px 16px',
                  borderRadius: '8px',
                  fontSize: '14px',
                  fontWeight: 600,
                  cursor: 'pointer'
                }}
              >
                Switch to Pickup
              </button>
            )}
          </div>
        </div>
      )}

      {/* Error State */}
      {alertState === 'error' && (
        <div>
          <p
            style={{
              margin: '0 0 8px 0',
              fontSize: '14px',
              color: themeColors.text
            }}
          >
            {validationResult.message || 'Validation failed'}
          </p>
          {validationResult.reason && (
            <p
              style={{
                margin: '8px 0 0 0',
                fontSize: '12px',
                color: themeColors.textSecondary,
                fontStyle: 'italic'
              }}
            >
              Reason: {validationResult.reason}
            </p>
          )}
        </div>
      )}

      {/* Override Form (if shown) */}
      {showOverrideForm && onOverride && (
        <div
          style={{
            marginTop: '16px',
            paddingTop: '16px',
            borderTop: `1px solid ${themeColors.border}`
          }}
        >
          <h4
            style={{
              margin: '0 0 12px 0',
              fontSize: '14px',
              fontWeight: 600,
              color: themeColors.text
            }}
          >
            Request Delivery Override
          </h4>
          <p
            style={{
              margin: '0 0 12px 0',
              fontSize: '12px',
              color: themeColors.textSecondary
            }}
          >
            This will request manager approval for out-of-zone delivery.
          </p>
          <div style={{ display: 'flex', gap: '8px' }}>
            <button
              onClick={() => {
                onOverride();
                setShowOverrideForm(false);
              }}
              style={{
                flex: 1,
                backgroundColor: themeColors.primary,
                color: '#18181b',
                border: 'none',
                padding: '10px 16px',
                borderRadius: '8px',
                fontSize: '14px',
                fontWeight: 600,
                cursor: 'pointer'
              }}
            >
              Confirm Request
            </button>
            <button
              onClick={() => setShowOverrideForm(false)}
              style={{
                flex: 1,
                backgroundColor: 'transparent',
                color: themeColors.text,
                border: `2px solid ${themeColors.border}`,
                padding: '10px 16px',
                borderRadius: '8px',
                fontSize: '14px',
                fontWeight: 600,
                cursor: 'pointer'
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}

      {/* Additional message or reason */}
      {validationResult.reason && validationResult.reason !== 'VALIDATION_SERVICE_UNAVAILABLE' && (
        <div
          style={{
            marginTop: '12px',
            padding: '8px 12px',
            backgroundColor: 'var(--pos-s-warn-bg)',
            borderRadius: '6px',
            fontSize: '12px',
            color: themeColors.warning
          }}
        >
          <div>{validationResult.reason}</div>
        </div>
      )}
    </div>
  );
};
