import { useEffect, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { LuLock } from "react-icons/lu";
import { useAppLockStore } from "../../stores/appLockStore";
import { PIN_MAX_LENGTH, checkPin, sanitizePin } from "../../utils/appLock";

/**
 * 启动锁屏。
 *
 * 只在 `status === "locked"` 时渲染，全屏遮住主界面；解锁成功后由 store 把状态切成
 * `unlocked`，App 才开始加载账户与邮件。校验本身在后端，这里不持有任何凭证。
 */
export function AppLockScreen() {
  const { t } = useTranslation();
  const { unlock, busy, error } = useAppLockStore();
  const [pin, setPin] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);

  // 锁屏是唯一可交互的东西，进来直接聚焦，省掉用户点一下输入框
  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const issue = checkPin(pin);
  const invalid = issue !== null;

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy || invalid) return;
    const ok = await unlock(pin);
    // 失败后清空输入：用户多半是打错了，留着旧值还得先全选删除
    if (!ok) setPin("");
  };

  return (
    <div className="app-lock-screen">
      <form className="app-lock-card" onSubmit={handleSubmit}>
        <LuLock size={30} />
        <h2>{t("appLock.title")}</h2>
        <p className="app-lock-hint">{t("appLock.subtitle")}</p>
        <input
          ref={inputRef}
          type="password"
          inputMode="numeric"
          autoComplete="off"
          className="app-lock-input"
          value={pin}
          maxLength={PIN_MAX_LENGTH}
          placeholder={t("appLock.pinPlaceholder")}
          onChange={(e) => setPin(sanitizePin(e.target.value))}
        />
        <button type="submit" className="app-lock-submit" disabled={busy || invalid}>
          {t("appLock.unlock")}
        </button>
        {/* 按钮只是灰着不说明原因，用户会以为输入法坏了；空输入时不提示，避免一进来就报错 */}
        {issue && pin.length > 0 && <p className="app-lock-hint">{t(`appLock.issue.${issue}`)}</p>}
        {error && <p className="app-lock-error">{t(error)}</p>}
      </form>
    </div>
  );
}