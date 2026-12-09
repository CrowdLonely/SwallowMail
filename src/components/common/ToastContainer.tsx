import { LuCircleCheck, LuCircleX, LuInfo } from "react-icons/lu";
import { useMailStore } from "../../stores/mailStore";

export function ToastContainer() {
  const { toasts, dismissToast } = useMailStore();

  if (toasts.length === 0) return null;

  return (
    <div className="toast-container">
      {toasts.map((toast) => (
        <div
          key={toast.id}
          className={`toast toast-${toast.type}`}
          onClick={() => dismissToast(toast.id)}
        >
          <span className="toast-icon">
            {toast.type === "success" && <LuCircleCheck size={15} />}
            {toast.type === "error" && <LuCircleX size={15} />}
            {toast.type === "info" && <LuInfo size={15} />}
          </span>
          <span className="toast-message">{toast.message}</span>
          {toast.action && (
            <button
              className="toast-action"
              onClick={(e) => {
                e.stopPropagation();
                toast.action?.onClick();
              }}
            >
              {toast.action.label}
            </button>
          )}
        </div>
      ))}
    </div>
  );
}