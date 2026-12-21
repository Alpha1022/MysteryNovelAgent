interface Props {
  name: string;
  order: string;
  disabled: boolean;
  setName: (value: string) => void;
  setOrder: (value: string) => void;
}

/** 卷号为独立的可选值，输入框不使用浏览器会自动步进到 1 的数字控件。 */
export default function SeriesFields({ name, order, disabled, setName, setOrder }: Props) {
  return (
    <div className="series-row">
      <label className="modal-label">
        系列
        <input
          value={name}
          placeholder="无系列"
          onChange={(e) => {
            setName(e.target.value);
            if (!e.target.value.trim()) setOrder("");
          }}
          disabled={disabled}
        />
      </label>
      <label className="modal-label">
        卷号（选填）
        <input
          inputMode="numeric"
          value={name.trim() ? order : ""}
          placeholder="留空不编号"
          onChange={(e) => {
            const value = e.target.value.normalize("NFKC").trim();
            if (!value || (/^[1-9]\d*$/.test(value) && Number.isSafeInteger(Number(value)))) {
              setOrder(value);
            }
          }}
          disabled={disabled || !name.trim()}
        />
      </label>
    </div>
  );
}
