"""Generate crisp inline SVG technical diagrams for Mini-SQLite book."""

DIAGRAMS = {
    "arch_overview": """<figure class="diagram-box">
<svg viewBox="0 0 760 330" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="330" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="26" text-anchor="middle" font-size="14" font-weight="700" fill="#1e293b">mini-sqlite 六层内核架构全景图</text>

  <!-- Layer 1 -->
  <rect x="40" y="42" width="680" height="38" rx="6" fill="#eff6ff" stroke="#3b82f6" stroke-width="1.5"/>
  <text x="380" y="66" text-anchor="middle" font-size="12" font-weight="600" fill="#1d4ed8">① 连接与交互层：REPL / CLI (clap) · OS flock 排他锁 · 外部 -wal/-journal 拒绝保护</text>

  <!-- Layer 2 -->
  <rect x="40" y="92" width="680" height="42" rx="6" fill="#fef3c7" stroke="#d97706" stroke-width="1.5"/>
  <text x="380" y="111" text-anchor="middle" font-size="12" font-weight="600" fill="#92400e">② SQL 前端与语义层：Lexer → Pratt Parser → Binder → 3VL / Affinity / 精确 i64↔f64 比较</text>
  <text x="380" y="127" text-anchor="middle" font-size="10.5" fill="#78350f">src/sql/{lexer, parser, ast, binder, truth, affinity, collation, comparison}.rs</text>

  <!-- Layer 3 -->
  <rect x="40" y="146" width="332" height="44" rx="6" fill="#ecfdf5" stroke="#059669" stroke-width="1.5"/>
  <text x="206" y="166" text-anchor="middle" font-size="12" font-weight="600" fill="#065f46">③ 查询规划器 (Logical → Physical)</text>
  <text x="206" y="182" text-anchor="middle" font-size="10" fill="#047857">RowidSeek · IndexScan · NLJ · SortGroupAgg</text>

  <!-- Layer 4 -->
  <rect x="388" y="146" width="332" height="44" rx="6" fill="#f3e8ff" stroke="#7c3aed" stroke-width="1.5"/>
  <text x="554" y="166" text-anchor="middle" font-size="12" font-weight="600" fill="#5b21b6">④ VDBE 字节码与执行引擎</text>
  <text x="554" y="182" text-anchor="middle" font-size="10" fill="#6d28d9">Opcode · EXPLAIN · Sorter · Accumulator</text>

  <!-- Layer 5 -->
  <rect x="40" y="202" width="680" height="46" rx="6" fill="#fee2e2" stroke="#dc2626" stroke-width="1.5"/>
  <text x="380" y="222" text-anchor="middle" font-size="12" font-weight="600" fill="#991b1b">⑤ 统一事务与并发层：WriteTransaction 写集 · StatementGuard (Savepoint)</text>
  <text x="380" y="239" text-anchor="middle" font-size="10.5" fill="#7f1d1d">Rollback Journal (-mini-journal 11步恢复)  |  WAL (-mini-wal + Snapshot Registry 保护 Checkpoint)</text>

  <!-- Layer 6 -->
  <rect x="40" y="260" width="680" height="52" rx="6" fill="#f1f5f9" stroke="#475569" stroke-width="1.5"/>
  <text x="380" y="281" text-anchor="middle" font-size="12" font-weight="600" fill="#0f172a">⑥ 存储与格式层：Table B+Tree (0x0D/0x05) · Index B-Tree (0x0A/0x02) · N-Way 分裂</text>
  <text x="380" y="299" text-anchor="middle" font-size="10.5" fill="#334155">Overflow 链表 · Freelist · Slotted Page · Varint/Record · 分离式干净缓存 · trait Storage</text>
</svg>
<figcaption>图 0-1：mini-sqlite 自顶向下的六层内核架构与模块边界</figcaption>
</figure>""",

    "page1_header": """<figure class="diagram-box">
<svg viewBox="0 0 760 155" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="155" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">SQLite 3 主库文件 Page 1 与普通页（Page N ≥ 2）字节偏移对比</text>
  <text x="40" y="54" font-size="11.5" font-weight="600" fill="#334155">Page 1 (sqlite_schema 根页)</text>
  <rect x="220" y="38" width="130" height="32" fill="#dbeafe" stroke="#2563eb"/>
  <text x="285" y="58" text-anchor="middle" font-size="10.5" fill="#1e40af">100B 文件头 (0..100)</text>
  <rect x="350" y="38" width="58" height="32" fill="#fef3c7" stroke="#d97706"/>
  <text x="379" y="58" text-anchor="middle" font-size="10" fill="#92400e">B-Tree头</text>
  <rect x="408" y="38" width="312" height="32" fill="#dcfce7" stroke="#16a34a"/>
  <text x="564" y="58" text-anchor="middle" font-size="10.5" fill="#166534">Cell 指针数组 ──▶   ◀── Cell 内容区 (至 4096)</text>

  <text x="40" y="108" font-size="11.5" font-weight="600" fill="#334155">Page N (N ≥ 2 普通页)</text>
  <rect x="220" y="92" width="58" height="32" fill="#fef3c7" stroke="#d97706"/>
  <text x="249" y="112" text-anchor="middle" font-size="10" fill="#92400e">B-Tree头</text>
  <rect x="278" y="92" width="442" height="32" fill="#dcfce7" stroke="#16a34a"/>
  <text x="499" y="112" text-anchor="middle" font-size="10.5" fill="#166534">Cell 指针数组 ──▶      可用空间 (共 4096B)      ◀── Cell 内容区</text>
  <text x="380" y="142" text-anchor="middle" font-size="10" fill="#64748b">关键不变量：PageId::btree_header_offset() 在 Page 1 返回 100，其余页返回 0</text>
</svg>
<figcaption>图 2-1：Page 1 的 100 字节文件头特例及其对 B-Tree 页头偏移的影响</figcaption>
</figure>""",

    "slotted_page": """<figure class="diagram-box">
<svg viewBox="0 0 760 170" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="170" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">4096 字节 Slotted Page 双向增长布局</text>
  <rect x="35" y="45" width="95" height="62" rx="4" fill="#fef3c7" stroke="#d97706" stroke-width="1.5"/>
  <text x="82" y="72" text-anchor="middle" font-size="11" font-weight="700" fill="#92400e">页头 (8/12B)</text>
  <text x="82" y="90" text-anchor="middle" font-size="9.5" fill="#78350f">type/count/start</text>

  <rect x="132" y="45" width="135" height="62" rx="4" fill="#dbeafe" stroke="#2563eb" stroke-width="1.5"/>
  <text x="200" y="69" text-anchor="middle" font-size="11" font-weight="700" fill="#1e40af">Cell 指针数组</text>
  <text x="200" y="88" text-anchor="middle" font-size="9.5" fill="#1d4ed8">u16 BE 偏移 · 键序排列</text>

  <rect x="269" y="45" width="175" height="62" rx="4" fill="#f8fafc" stroke="#94a3b8" stroke-dasharray="5,4"/>
  <text x="356" y="73" text-anchor="middle" font-size="11" font-weight="600" fill="#64748b">未分配空闲区</text>
  <text x="356" y="91" text-anchor="middle" font-size="9.5" fill="#94a3b8">──▶   向中间夹逼   ◀──</text>

  <rect x="446" y="45" width="279" height="62" rx="4" fill="#dcfce7" stroke="#16a34a" stroke-width="1.5"/>
  <text x="585" y="69" text-anchor="middle" font-size="11" font-weight="700" fill="#166534">Cell 内容区 (最低 4B/槽)</text>
  <text x="585" y="88" text-anchor="middle" font-size="9.5" fill="#15803d">[Cell 2] [Cell 0] [Freeblock] [Cell 1]</text>

  <path d="M 190 107 Q 360 148 525 107" fill="none" stroke="#2563eb" stroke-width="1.5" stroke-dasharray="4,3"/>
  <text x="356" y="150" text-anchor="middle" font-size="10.5" fill="#1e40af">排序只移动 2 字节指针，不搬动变长 Cell 本体</text>
</svg>
<figcaption>图 5-1：Slotted Page 指针数组向下生长、Cell 内容区向上生长</figcaption>
</figure>""",

    "overflow_layout": """<figure class="diagram-box">
<svg viewBox="0 0 760 155" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="155" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">Payload Overflow Page 溢出页链表（4096B 页 · Table 阈值 4061B / Index 阈值 1002B）</text>

  <rect x="30" y="48" width="205" height="68" rx="6" fill="#fef3c7" stroke="#d97706" stroke-width="1.5"/>
  <text x="132" y="70" text-anchor="middle" font-size="11" font-weight="700" fill="#92400e">B-Tree 页 Cell</text>
  <text x="132" y="88" text-anchor="middle" font-size="10" fill="#78350f">本地 Payload (L 字节)</text>
  <text x="132" y="104" text-anchor="middle" font-size="9.5" fill="#b45309">+ first_overflow: u32 BE</text>

  <line x1="235" y1="82" x2="282" y2="82" stroke="#b45309" stroke-width="2" marker-end="url(#arr)"/>
  <defs><marker id="arr" markerWidth="8" markerHeight="8" refX="6" refY="3" orient="auto"><path d="M0,0 L0,6 L6,3 z" fill="#b45309"/></marker></defs>

  <rect x="285" y="48" width="185" height="68" rx="6" fill="#dbeafe" stroke="#2563eb" stroke-width="1.5"/>
  <text x="377" y="70" text-anchor="middle" font-size="11" font-weight="700" fill="#1e40af">Overflow Page #1</text>
  <text x="377" y="88" text-anchor="middle" font-size="10" fill="#1d4ed8">next: u32 BE (4B)</text>
  <text x="377" y="104" text-anchor="middle" font-size="9.5" fill="#1e3a8a">Payload 切片 (4092B)</text>

  <line x1="470" y1="82" x2="517" y2="82" stroke="#b45309" stroke-width="2" marker-end="url(#arr)"/>

  <rect x="520" y="48" width="205" height="68" rx="6" fill="#dcfce7" stroke="#16a34a" stroke-width="1.5"/>
  <text x="622" y="70" text-anchor="middle" font-size="11" font-weight="700" fill="#166534">Overflow Page #2 (尾)</text>
  <text x="622" y="88" text-anchor="middle" font-size="10" fill="#15803d">next = 0 (4B)</text>
  <text x="622" y="104" text-anchor="middle" font-size="9.5" fill="#14532d">剩余 Payload 字节</text>

  <text x="380" y="138" text-anchor="middle" font-size="10" fill="#64748b">实测：1200B 文本创建二级索引 ix_a 后，Payload=1204B &gt; 1002B，保留 489B 本地 + 715B 溢出页</text>
</svg>
<figcaption>图 6-1：SQLite 溢出页链表结构与 1200 字节文本索引溢出实例</figcaption>
</figure>""",

    "three_way_split": """<figure class="diagram-box">
<svg viewBox="0 0 760 185" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="185" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">变长记录极端案例：[1800B, 3000B, 1800B] 必须执行 3-Way 分裂</text>

  <rect x="285" y="42" width="190" height="36" rx="5" fill="#fef3c7" stroke="#d97706" stroke-width="1.5"/>
  <text x="380" y="65" text-anchor="middle" font-size="11" font-weight="700" fill="#92400e">Root (0x05) [ sep=1 | sep=2 ]</text>

  <line x1="330" y1="78" x2="140" y2="112" stroke="#475569" stroke-width="1.5"/>
  <line x1="380" y1="78" x2="380" y2="112" stroke="#475569" stroke-width="1.5"/>
  <line x1="430" y1="78" x2="620" y2="112" stroke="#475569" stroke-width="1.5"/>

  <rect x="45" y="112" width="190" height="44" rx="5" fill="#dcfce7" stroke="#16a34a" stroke-width="1.5"/>
  <text x="140" y="132" text-anchor="middle" font-size="11" font-weight="600" fill="#166534">Leaf A (0x0D)</text>
  <text x="140" y="148" text-anchor="middle" font-size="10" fill="#15803d">Key 1 · 1804B ✅</text>

  <rect x="285" y="112" width="190" height="44" rx="5" fill="#dbeafe" stroke="#2563eb" stroke-width="1.5"/>
  <text x="380" y="132" text-anchor="middle" font-size="11" font-weight="600" fill="#1e40af">Leaf B (0x0D)</text>
  <text x="380" y="148" text-anchor="middle" font-size="10" fill="#1d4ed8">Key 2 · 3004B ✅</text>

  <rect x="525" y="112" width="190" height="44" rx="5" fill="#dcfce7" stroke="#16a34a" stroke-width="1.5"/>
  <text x="620" y="132" text-anchor="middle" font-size="11" font-weight="600" fill="#166534">Leaf C (0x0D)</text>
  <text x="620" y="148" text-anchor="middle" font-size="10" fill="#15803d">Key 3 · 1804B ✅</text>

  <text x="380" y="174" text-anchor="middle" font-size="10" fill="#dc2626">任何二分切分都会产生 1800 + 3000 = 4800B &gt; 4096B，因此 SplitResult 必须返回 K ≥ 2 个子页！</text>
</svg>
<figcaption>图 9-1：SplitResult 多页划分化解变长记录二分不可行问题（已通过 dbstat 实测：internal|1, leaf|3）</figcaption>
</figure>""",

    "table_vs_index_btree": """<figure class="diagram-box">
<svg viewBox="0 0 760 220" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="220" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="195" y="26" text-anchor="middle" font-size="12.5" font-weight="700" fill="#065f46">Table B+Tree (0x05 / 0x0D)</text>
  <text x="565" y="26" text-anchor="middle" font-size="12.5" font-weight="700" fill="#991b1b">Index B-Tree (0x02 / 0x0A)</text>
  <line x1="380" y1="16" x2="380" y2="205" stroke="#cbd5e1" stroke-dasharray="4,4"/>

  <!-- Left: Table B+Tree -->
  <rect x="125" y="46" width="140" height="36" rx="5" fill="#d1fae5" stroke="#059669" stroke-width="1.5"/>
  <text x="195" y="69" text-anchor="middle" font-size="11" font-weight="600" fill="#065f46">[ 30 | 60 ] (仅导航)</text>
  <line x1="160" y1="82" x2="80" y2="122" stroke="#059669" stroke-width="1.5"/>
  <line x1="195" y1="82" x2="195" y2="122" stroke="#059669" stroke-width="1.5"/>
  <line x1="230" y1="82" x2="310" y2="122" stroke="#059669" stroke-width="1.5"/>
  <rect x="25" y="122" width="106" height="40" rx="5" fill="#ecfdf5" stroke="#10b981"/>
  <text x="78" y="146" text-anchor="middle" font-size="10.5" fill="#065f46">[10, 20, 30]</text>
  <rect x="142" y="122" width="106" height="40" rx="5" fill="#ecfdf5" stroke="#10b981"/>
  <text x="195" y="146" text-anchor="middle" font-size="10.5" fill="#065f46">[40, 50, 60]</text>
  <rect x="259" y="122" width="106" height="40" rx="5" fill="#ecfdf5" stroke="#10b981"/>
  <text x="312" y="146" text-anchor="middle" font-size="10.5" fill="#065f46">[70, 80, 90]</text>
  <text x="195" y="190" text-anchor="middle" font-size="10" fill="#047857">100% 记录在叶节点 · 顺序扫描只走叶层</text>

  <!-- Right: Index B-Tree -->
  <rect x="495" y="46" width="140" height="36" rx="5" fill="#fee2e2" stroke="#dc2626" stroke-width="1.5"/>
  <text x="565" y="69" text-anchor="middle" font-size="11" font-weight="600" fill="#991b1b">[ 30 | 60 ] (真实记录!)</text>
  <line x1="530" y1="82" x2="450" y2="122" stroke="#dc2626" stroke-width="1.5"/>
  <line x1="565" y1="82" x2="565" y2="122" stroke="#dc2626" stroke-width="1.5"/>
  <line x1="600" y1="82" x2="680" y2="122" stroke="#dc2626" stroke-width="1.5"/>
  <rect x="395" y="122" width="106" height="40" rx="5" fill="#fef2f2" stroke="#ef4444"/>
  <text x="448" y="146" text-anchor="middle" font-size="10.5" fill="#991b1b">[10, 20]</text>
  <rect x="512" y="122" width="106" height="40" rx="5" fill="#fef2f2" stroke="#ef4444"/>
  <text x="565" y="146" text-anchor="middle" font-size="10.5" fill="#991b1b">[40, 50]</text>
  <rect x="629" y="122" width="106" height="40" rx="5" fill="#fef2f2" stroke="#ef4444"/>
  <text x="682" y="146" text-anchor="middle" font-size="10.5" fill="#991b1b">[70, 80, 90]</text>
  <text x="565" y="190" text-anchor="middle" font-size="10" fill="#b91c1c">实测 1000 行索引 = 998 叶 + 2 内部 · 必须中序遍历！</text>
</svg>
<figcaption>图 16-1：SQLite Table B+Tree 与 Index B-Tree 内部节点存键语义的本质差异</figcaption>
</figure>""",

    "wal_mvcc_timeline": """<figure class="diagram-box">
<svg viewBox="0 0 760 220" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="220" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="25" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">WAL + Snapshot Registry 防止 Checkpoint 破坏旧读事务快照隔离</text>

  <!-- Swimlanes -->
  <text x="30" y="65" font-size="11" font-weight="700" fill="#1e40af">读事务 R</text>
  <line x1="115" y1="60" x2="725" y2="60" stroke="#93c5fd" stroke-width="2"/>
  <text x="30" y="110" font-size="11" font-weight="700" fill="#92400e">写事务 W</text>
  <line x1="115" y1="105" x2="725" y2="105" stroke="#fcd34d" stroke-width="2"/>
  <text x="30" y="155" font-size="11" font-weight="700" fill="#991b1b">Checkpoint</text>
  <line x1="115" y1="150" x2="725" y2="150" stroke="#fca5a5" stroke-width="2"/>

  <!-- T1 -->
  <circle cx="170" cy="60" r="6" fill="#2563eb"/>
  <text x="170" y="45" text-anchor="middle" font-size="9.5" fill="#1e40af">T1: 登记 mark=0</text>
  <!-- T2 -->
  <rect x="250" y="92" width="110" height="26" rx="4" fill="#fef3c7" stroke="#d97706"/>
  <text x="305" y="109" text-anchor="middle" font-size="9.5" fill="#92400e">T2: 追加 Frame 1 (x=2)</text>
  <!-- T3 -->
  <rect x="385" y="137" width="130" height="26" rx="4" fill="#fee2e2" stroke="#dc2626"/>
  <text x="450" y="154" text-anchor="middle" font-size="9.5" fill="#991b1b">T3: safe_limit=0 停驻!</text>
  <!-- T4 -->
  <circle cx="545" cy="60" r="6" fill="#16a34a"/>
  <text x="545" y="45" text-anchor="middle" font-size="9.5" fill="#166534">T4: 读主库得 x=1 ✅</text>
  <!-- T5 -->
  <circle cx="615" cy="60" r="6" fill="#64748b"/>
  <text x="615" y="79" text-anchor="middle" font-size="9.5" fill="#475569">T5: Drop 注销</text>
  <!-- T6 -->
  <rect x="640" y="137" width="82" height="26" rx="4" fill="#dcfce7" stroke="#16a34a"/>
  <text x="681" y="154" text-anchor="middle" font-size="9.5" fill="#166534">T6: 回写并清零</text>

  <text x="380" y="198" text-anchor="middle" font-size="10.5" fill="#334155">不变量：Checkpoint 绝不回写 frame_no &gt; min(WalState::readers.values())</text>
</svg>
<figcaption>图 23-1：RAII Snapshot Registry 保护下的 WAL 并发时间线</figcaption>
</figure>""",

    "varint_vs_leb128": """<figure class="diagram-box">
<svg viewBox="0 0 760 155" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="155" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">SQLite 1–9 字节大端 Varint 位布局（区别于小端 LEB128）</text>
  <rect x="35" y="45" width="72" height="44" rx="4" fill="#dbeafe" stroke="#2563eb"/><text x="71" y="64" text-anchor="middle" font-size="10" font-weight="700" fill="#1e40af">Byte 0</text><text x="71" y="80" text-anchor="middle" font-size="9" fill="#1d4ed8">1 | 7b MSB</text>
  <rect x="115" y="45" width="72" height="44" rx="4" fill="#dbeafe" stroke="#2563eb"/><text x="151" y="64" text-anchor="middle" font-size="10" font-weight="700" fill="#1e40af">Byte 1</text><text x="151" y="80" text-anchor="middle" font-size="9" fill="#1d4ed8">1 | 7 bits</text>
  <text x="235" y="72" text-anchor="middle" font-size="14" fill="#64748b">· · ·</text>
  <rect x="285" y="45" width="84" height="44" rx="4" fill="#dbeafe" stroke="#2563eb"/><text x="327" y="64" text-anchor="middle" font-size="10" font-weight="700" fill="#1e40af">Byte 7</text><text x="327" y="80" text-anchor="middle" font-size="9" fill="#1d4ed8">1 | 7 bits</text>
  <rect x="378" y="45" width="118" height="44" rx="4" fill="#fef3c7" stroke="#d97706" stroke-width="1.5"/><text x="437" y="64" text-anchor="middle" font-size="10" font-weight="700" fill="#92400e">Byte 8 (第9字节)</text><text x="437" y="80" text-anchor="middle" font-size="9" fill="#b45309">完整 8 bits (无续接位!)</text>
  <rect x="520" y="45" width="205" height="44" rx="4" fill="#ecfdf5" stroke="#059669"/><text x="622" y="64" text-anchor="middle" font-size="10.5" font-weight="700" fill="#065f46">总有效位 = 8×7 + 8 = 64b</text><text x="622" y="80" text-anchor="middle" font-size="9" fill="#047857">覆盖完整 u64 / 补码负 rowid</text>
  <text x="380" y="132" text-anchor="middle" font-size="10" fill="#475569">高位先行（大端）：前 8 字节最高位 0x80 表示后继存在；第 9 字节全部 8 位皆为有效数值位</text>
</svg>
<figcaption>图 4-1：SQLite 1–9 字节大端 Varint 位结构与 64 位无损编码原理</figcaption>
</figure>""",

    "vdbe_execution_loop": """<figure class="diagram-box">
<svg viewBox="0 0 760 185" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="185" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">VDBE 寄存器字节码虚拟机执行循环（Vm::step）</text>
  <rect x="35" y="48" width="145" height="92" rx="6" fill="#eff6ff" stroke="#3b82f6"/><text x="107" y="70" text-anchor="middle" font-size="11" font-weight="700" fill="#1d4ed8">CompiledProgram</text><text x="107" y="90" text-anchor="middle" font-size="9.5" fill="#1e40af">00: Init -&gt; 1</text><text x="107" y="106" text-anchor="middle" font-size="9.5" fill="#1e40af">02: OpenReadTable</text><text x="107" y="122" text-anchor="middle" font-size="9.5" fill="#1e40af">05: ResultRow / Next</text>
  <rect x="215" y="48" width="160" height="92" rx="6" fill="#f3e8ff" stroke="#7c3aed" stroke-width="1.5"/><text x="295" y="72" text-anchor="middle" font-size="11.5" font-weight="700" fill="#5b21b6">Dispatch Loop (pc)</text><text x="295" y="94" text-anchor="middle" font-size="9.5" fill="#6d28d9">trace_pcs.push(pc)</text><text x="295" y="112" text-anchor="middle" font-size="9.5" fill="#6d28d9">pc += 1; match op</text><text x="295" y="128" text-anchor="middle" font-size="9.5" fill="#7c3aed">ResultRow 暂停交还控制权</text>
  <rect x="410" y="48" width="145" height="92" rx="6" fill="#fef3c7" stroke="#d97706"/><text x="482" y="70" text-anchor="middle" font-size="11" font-weight="700" fill="#92400e">RegisterFile</text><text x="482" y="90" text-anchor="middle" font-size="9.5" fill="#78350f">r[1]: key / pred</text><text x="482" y="106" text-anchor="middle" font-size="9.5" fill="#78350f">r[2..k]: 投影输出</text><text x="482" y="122" text-anchor="middle" font-size="9.5" fill="#78350f">r[m]: Limit 计数器</text>
  <rect x="585" y="48" width="145" height="92" rx="6" fill="#ecfdf5" stroke="#059669"/><text x="657" y="70" text-anchor="middle" font-size="11" font-weight="700" fill="#065f46">Cursors &amp; Sorter</text><text x="657" y="90" text-anchor="middle" font-size="9.5" fill="#047857">TableBtreeCursor</text><text x="657" y="106" text-anchor="middle" font-size="9.5" fill="#047857">IndexBtreeCursor</text><text x="657" y="122" text-anchor="middle" font-size="9.5" fill="#047857">EphemeralSorter</text>
  <text x="380" y="166" text-anchor="middle" font-size="10" fill="#475569">EXPLAIN SELECT 与真实 SELECT 共享同一份 CompiledProgram，100% 所见即所执</text>
</svg>
<figcaption>图 14-1：mini-sqlite VDBE 寄存器虚拟机核心运行状态机</figcaption>
</figure>""",

    "journal_11_steps": """<figure class="diagram-box">
<svg viewBox="0 0 760 165" xmlns="http://www.w3.org/2000/svg" font-family="'Noto Sans CJK SC', sans-serif">
  <rect x="0" y="0" width="760" height="165" rx="8" fill="#fafbfc" stroke="#d8dee9"/>
  <text x="380" y="24" text-anchor="middle" font-size="13" font-weight="700" fill="#1e293b">Rollback Journal 持久化屏障与崩溃恢复状态机</text>
  <rect x="25" y="48" width="122" height="54" rx="5" fill="#dbeafe" stroke="#2563eb"/><text x="86" y="70" text-anchor="middle" font-size="10" font-weight="700" fill="#1e40af">1. 写原始页镜像</text><text x="86" y="88" text-anchor="middle" font-size="9" fill="#1d4ed8">零头占位 + CRC32</text>
  <rect x="167" y="48" width="115" height="54" rx="5" fill="#fef3c7" stroke="#d97706"/><text x="224" y="70" text-anchor="middle" font-size="10" font-weight="700" fill="#92400e">2. sync + 魔数头</text><text x="224" y="88" text-anchor="middle" font-size="9" fill="#b45309">sync → Hot Journal</text>
  <rect x="302" y="48" width="132" height="54" rx="5" fill="#fee2e2" stroke="#dc2626"/><text x="368" y="70" text-anchor="middle" font-size="10" font-weight="700" fill="#991b1b">3. 写主库 .db</text><text x="368" y="88" text-anchor="middle" font-size="9" fill="#b91c1c">失败→立即回滚/锁定</text>
  <rect x="454" y="48" width="118" height="54" rx="5" fill="#f3e8ff" stroke="#7c3aed"/><text x="513" y="70" text-anchor="middle" font-size="10" font-weight="700" fill="#5b21b6">4. main_db.sync</text><text x="513" y="88" text-anchor="middle" font-size="9" fill="#6d28d9">新状态持久化落盘</text>
  <rect x="592" y="48" width="142" height="54" rx="5" fill="#dcfce7" stroke="#16a34a"/><text x="663" y="70" text-anchor="middle" font-size="10" font-weight="700" fill="#166534">5. 清零截断日志</text><text x="663" y="88" text-anchor="middle" font-size="9" fill="#15803d">journal.sync 正式提交</text>
  <text x="380" y="135" text-anchor="middle" font-size="10" fill="#dc2626">关键约束：若步骤 3 中途失败，必须通过 Hot Journal 恢复或进入 RecoveryRequired，绝不允许下次提交清空日志！</text>
</svg>
<figcaption>图 21-1：Rollback Journal 双重 sync 屏障与失败恢复状态保护</figcaption>
</figure>""",
}
