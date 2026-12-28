-- Creo Inspector Bundled Deck Script — Vantage Point (vp-app#0)
-- `~/.config/creo/decks/vp-app.luau` に配置するとローカル上書きとして即時ホットリロードされます。
-- 1:1 `bind="..."` 項目は `nil` を返すことで KDL の宣言的 bind（型・min..max・Reset 正本）へ委譲し、
-- KDL に仮想マクロノブ（例: `knob "macro.sidebar_density" min=0.0 max=1.0 step=0.05 default=0.5`）を
-- 足したときだけ `macros` テーブルで複数実フィールドへ展開できます。

local deck = kdl.deck(DECK_KDL)

local function clamp(x: number, lo: number, hi: number): number
    if x < lo then
        return lo
    end
    if x > hi then
        return hi
    end
    return x
end

local function round_step(x: number, step: number): number
    return math.floor(x / step + 0.5) * step
end

local macros = {
    ["macro.center_width"] = function(val: number, app)
        local t = clamp(tonumber(val) or 0.5, 0.0, 1.0)
        local lpeak = round_step(440.0 - t * 240.0, 4.0)
        local rpeak = round_step(540.0 - t * 220.0, 4.0)
        app:set("shell.sidebar.width", lpeak)
        app:set("shell.rrail.drawer_width", rpeak)
        return true
    end,
    ["macro.sidebar_density"] = function(val: number, app)
        local t = clamp(tonumber(val) or 0.5, 0.0, 1.0)
        app:set("sidebar.card.padding", 4.0 + t * 16.0)
        app:set("sidebar.list.gap", 2.0 + t * 14.0)
        app:set("sidebar.repo_icon.size", 18.0 + t * 14.0)
        return true
    end,
    ["macro.ambient_glow"] = function(val: number, app)
        local t = clamp(tonumber(val) or 0.75, 0.0, 1.0)
        app:set("ambient.sweep.opacity", 0.05 + t * 0.95)
        app:set("ambient.guide.opacity", t * 0.85)
        return true
    end,
}

-- Lane ページの密度ノブ。control id は deck 内で一意なので別名にし、展開は同じ handler を使う
-- （ノブの位置は 2 ページで別々に持つ）。
macros["macro.lane_density"] = macros["macro.sidebar_density"]

return {
    deck = deck,
    apply = function(control_id: string, val: any, app)
        local handler = macros[control_id]
        if handler ~= nil then
            return handler(val, app)
        end
        return nil
    end,
}
