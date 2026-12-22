import { useState, useEffect } from "react";
import PropTypes from "prop-types";
import { AI_PROVIDERS } from "@/shared/constants/providers";

export default function ProviderIcon({
  src,
  alt,
  size = 32,
  className = "",
  fallbackText = "?",
  fallbackColor,
}) {
  const [stage, setStage] = useState(0); // 0 = primary, 1 = .svg fallback, 2 = text fallback

  useEffect(() => {
    setStage(0);
  }, [src]);

  let primarySrc = src;
  if (src && src.startsWith("/providers/") && src.endsWith(".png")) {
    const providerId = src.substring(11, src.length - 4);
    if (AI_PROVIDERS[providerId]?.logo) {
      primarySrc = AI_PROVIDERS[providerId].logo;
    }
  }

  const svgFallbackSrc =
    primarySrc && primarySrc.startsWith("/providers/") && primarySrc.endsWith(".png")
      ? `${primarySrc.slice(0, -4)}.svg`
      : null;

  const activeSrc = stage === 0 ? primarySrc : stage === 1 ? svgFallbackSrc : null;

  if (!activeSrc || stage >= 2) {
    return (
      <span
        className={`inline-flex items-center justify-center font-bold rounded-lg ${className}`.trim()}
        style={{
          width: size,
          height: size,
          color: fallbackColor,
          fontSize: Math.max(10, Math.floor(size * 0.38)),
        }}
      >
        {fallbackText}
      </span>
    );
  }

  return (
    <img
      src={activeSrc}
      alt={alt}
      width={size}
      height={size}
      className={className}
      onError={() => {
        if (stage === 0 && svgFallbackSrc) {
          setStage(1);
        } else {
          setStage(2);
        }
      }}
    />
  );
}

ProviderIcon.propTypes = {
  src: PropTypes.string,
  alt: PropTypes.string,
  size: PropTypes.number,
  className: PropTypes.string,
  fallbackText: PropTypes.string,
  fallbackColor: PropTypes.string,
};
