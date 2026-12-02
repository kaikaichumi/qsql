# qsql-zhtw-eval 授權盤點（M0）

- 資料集版本：0.1-draft
- 盤點日期：2026-11-01（所有網頁與檔案均於此日由建置腳本或人工擷取；FAQ 檔案的擷取時間戳記為 UTC，對應台灣時間 2026-11-01 凌晨）
- 盤點原則（規格第 2 節第 6 點）：每個來源都要允許再散布衍生資料；不允許的，只提供可重現的下載與重建腳本。

| 來源 | 授權 | 可否隨本資料集再散布 | 結論 |
|---|---|---|---|
| DRCD（台達閱讀理解資料集） | CC BY-SA 3.0（README 明示） | 可（需標示來源、相同方式分享） | 採用：文件、段落、問題、答案 |
| 全國法規資料庫（法務部 Open API） | 政府資料開放授權條款－第1版（OGDL-1.0） | 可（需顯名標示） | 採用：法律全部、法規命令受上限 |
| 政府資料開放平臺 FAQ 資料集（78 個） | 政府資料開放授權條款－第1版（每個資料集頁面之「授權方式」欄位均為此值） | 可（需顯名標示） | 採用：問答對 |
| 中文維基百科段落（Cohere/wikipedia-2023-11-embed-multilingual-v3, zh） | 文字：CC BY-SA 3.0／4.0 + GFDL；向量：資料卡**未載明任何授權** | 文字可；向量**不可** | 文字放在 `corpus/wiki-zh.passages.jsonl`；向量只留本機，不散布，附重建腳本 |

---

## 1. DRCD — Delta Reading Comprehension Dataset

- 來源：<https://github.com/DRCKnowledgeTeam/DRCD>（master，最後一次 commit `b944790de5af02c5fbb7cd9cb1473d27d169eebf`，2020-04-21）
- 取得檔案：`DRCD_training.json`、`DRCD_dev.json`、`DRCD_test.json`、`README.md`（皆由 raw.githubusercontent.com 下載，存於 `eval/raw/drcd/`）
- 授權名稱：**CC BY-SA 3.0**（Creative Commons 姓名標示－相同方式分享 3.0）
- 授權載明位置：儲存庫**沒有** LICENSE 檔，授權只寫在 README.md 的「Copyright Notice 版權聲明」一節。原文如下：

  > 本資料集整理、改編自維基百科，其內容以CC-BY-SA 3.0條款發布。
  > 台達電子對於本資料集內容之正確性不為任何擔保，且不就因使用或倚賴本資料集而引致的任何損失，承擔任何責任。
  > CC-BY-SA 3.0相關條款請參考以下連結
  > http://creativecommons.org/licenses/by-sa/3.0/
  >
  > DRCD is compiled and adapted from Wikipedia and its content is published under the terms of CC-BY-SA 3.0. Delta Electronics, Inc. makes no representations or warranties of the correctness of the contents of DRCD and will not be liable for any loss or damage arising from the use or reliance on DRCD.
  >
  > CC-BY-SA 3.0 can be found at http://creativecommons.org/licenses/by-sa/3.0/

- 授權網址：<http://creativecommons.org/licenses/by-sa/3.0/>
- 驗證日期：2026-11-01
- 可再散布的範圍：段落原文、問題、答案與標註都可隨本資料集散布，條件是標示來源並以相同授權（CC BY-SA 3.0 或相容之後續版本）釋出衍生部分。規格第 12 節「DRCD 授權待確認」一項可以結案：授權有明示。
- 注意：DRCD 的段落改編自維基百科，維基百科本身為 CC BY-SA；兩者相容。
- 引用／標示文字：

  > 本資料集之 DRCD 部分（`drcd-*` 文件、`q-B2-*` 查詢）整理、改編自台達研究院（Delta Research Center）發布的 Delta Reading Comprehension Dataset（https://github.com/DRCKnowledgeTeam/DRCD ），依 CC BY-SA 3.0 授權。論文：Shao, C. C., Liu, T., Lai, Y., Tseng, Y., & Tsai, S. (2018). DRCD: a Chinese Machine Reading Comprehension Dataset. arXiv:1806.00920。

---

## 2. 全國法規資料庫（法務部）

- 來源網站：<https://law.moj.gov.tw/>
- 下載管道：全國法規資料庫 Open API（Swagger 文件 <https://law.moj.gov.tw/api/swagger/index.html>，API 描述：「提供全國法規資料庫 Open API 下載 XML/JSON　資料更新時間：2026/10/22」）
  - 中文法規（法律）：<https://law.moj.gov.tw/api/ch/law/json> → `ch_law.json.zip`（內含 `ChLaw.json`、`schema.csv`、`manifest.csv`「中文法規法律資料檔」）
  - 中文命令（法規命令）：<https://law.moj.gov.tw/api/ch/order/json> → `ch_order.json.zip`（內含 `ChOrder.json`「中文法規命令資料檔」）
  - 兩個 JSON 的 `UpdateDate` 均為 `2026/10/22`；下載時間 2026-10-31T18:32Z（台灣時間 2026-11-01）
  - 注意：舊版網址 `Law/LawSearchOpen.aspx` 與檔名 `ChLaw.json.zip`/`ChOrder.json.zip` 已不存在，現行入口只有上述 API。
- 授權名稱：**政府資料開放授權條款－第1版（Open Government Data License, version 1.0）**
- 授權載明位置：法務部網站「政府網站資料開放宣告」<https://law.moj.gov.tw/Service/Copyright.aspx>（全國法規資料庫網站頁尾連結）。原文第一、二點：

  > 一、授權方式及範圍
  > 為利各界廣為利用網站資料，法務部網站上刊載之所有資料與素材，其得受著作權保護之範圍，採政府資料開放授權條款－第1版發布，以無償、非專屬、得由使用者再授權之方式提供公眾使用，使用者得不限時間及地域，重製、改作、編輯、公開傳輸或為其他方式之利用，開發各種產品或服務（簡稱加值衍生物），此一授權行為不會嗣後撤回，使用者亦無須取得本機關之書面或其他方式授權；然使用時應註明出處。
  > 二、相關事項說明
  > (一) 本宣告範圍僅及於著作權保護之範圍，不及於其他智慧財產權利（包括但不限於專利、商標、及機關標誌之提供）。
  > (二) 當事人自行公開或依法令公開之個人資料是否得被蒐集、處理，及利用，使用者須自行依照個人資料保護法之相關規定，規劃並執行法律要求之相應措施。
  > (三) 部分的影音、圖像、樂譜、專人專案撰文或其他著作，經機關特別聲明須經同意方可使用者，不在本宣告所及範圍，其後續使用應另經機關同意。

- 另外，依著作權法第 9 條第 1 項第 1 款，憲法、法律、命令或公文不得為著作權之標的；條文本身沒有著作權，OGDL 授權涵蓋的是資料庫的編輯與整理。
- 驗證日期：2026-11-01
- 未能驗證的部分：網路上提及法務部另訂有「全國法規資料庫公開資料使用規範」（102-07-24 訂定、104-07-27 修正，要求加值衍生物註明「資料來源：全國法規資料庫」並遵守下載頻率）。本次在 law.moj.gov.tw 與 mojlaw.moj.gov.tw 都找不到現行版本的頁面（搜尋到的 LSID 指向別的規範），無法引用原文。其標示要求與 OGDL 的顯名聲明一致，本資料集一律照辦。
- 可再散布的範圍：法規全文與條文切塊可隨本資料集散布（含廢止法規），須保留顯名聲明。
- 引用／標示文字（依 OGDL 附件「顯名聲明」格式）：

  > 法務部 2026 全國法規資料庫 Open API「中文法規法律資料檔（ChLaw.json）」與「中文法規命令資料檔（ChOrder.json）」（資料更新時間 2026/10/22）。此開放資料依政府資料開放授權條款（Open Government Data License）進行公眾釋出，使用者於遵守本條款各項規定之前提下，得利用之。政府資料開放授權條款：https://data.gov.tw/license 。資料來源：全國法規資料庫（https://law.moj.gov.tw/ ）。

---

## 3. 政府資料開放平臺 FAQ 資料集

- 平臺：<https://data.gov.tw/>（數位發展部）
- 選取方式：以平臺「資料集清單」（資料集 6564，<https://data.gov.tw/datasets/export/csv>，52,576 筆）篩選名稱含「問答／FAQ／Q&A／問與答／常見問題」且提供 CSV／JSON／XML 直接下載的資料集，再逐一以平臺 REST API（`https://data.gov.tw/api/v2/rest/dataset/<id>`）取得詮釋資料與下載網址。共嘗試 117 個資料集，78 個有可解析的問答欄位而被採用，39 個未採用（原因見下表：多為只含 PDF 連結的「連結清單」、統計表或下載失敗）。
- 授權名稱：**政府資料開放授權條款－第1版（OGDL-1.0）**。每個採用的資料集，其資料集頁面「授權方式」欄位（資料集清單 CSV 的 `授權方式` 欄，與 REST API 的 `license` 代碼 `1`）都是「政府資料開放授權條款-第1版」。授權欄位值不是此值的資料集一律不採用（例如 163762「數位發展部常見問題澄清」為 CC0，本次未納入）。
- 授權條款原文（<https://data.gov.tw/license>，中華民國104年7月27日訂定），節錄授權、義務與顯名聲明：

  > 二、授與權利
  > (一)各機關所提供之開放資料，授權使用者不限目的、時間及地域、非專屬、不可撤回、免授權金進行利用，利用之方式包括重製、散布、公開傳輸、公開播送、公開口述、公開上映、公開演出、編輯、改作，包括但不限於開發各種產品或服務型態之衍生物。
  > (二)使用者得再轉授權他人為前項之利用。
  > (三)使用者依本條款規定利用開放資料，無須另行取得各資料提供機關之書面或其他方式授權。
  > (四)本條款之授權範圍不包括專利權及商標權。
  > 三、課予義務
  > (一)使用者利用依本條款提供之開放資料，視為同意遵守本條款之各項規定，並應以尊重第三人著作人格權之方式利用之。
  > (二)使用者利用依本條款提供之開放資料，及後續之衍生物，應以符合附件所示「顯名聲明」要求之方式，明確標示原資料提供機關之相關聲明；未盡顯名標示義務者，視為自始未取得開放資料之授權。
  > 四、版本更新及授權轉換
  > (二)本條款與「創用CC授權 姓名標示 4.0 國際版本」相容，使用者依本條款利用開放資料，如後續以「創用CC授權 姓名標示 4.0 國際版本」規定之方式利用，視為符合本條款之規定。
  > 附件：顯名聲明
  > 提供機關／單位 [年份] [開放資料釋出名稱與版本號]
  > 此開放資料依政府資料開放授權條款 (Open Government Data License) 進行公眾釋出，使用者於遵守本條款各項規定之前提下，得利用之。
  > 政府資料開放授權條款： https://data.gov.tw/license

- 驗證日期：2026-11-01
- 可再散布的範圍：問答內容可隨本資料集散布，並可轉換為 CC BY 4.0；須對每個資料集保留顯名聲明。
- 個人資料：有兩個資料集是民眾留言板（14519 汽車交通事故特別補償基金、11024 金管會民意信箱），問題為民眾原文；建置時已遮蔽電子郵件、手機號碼與身分證字號格式（見 DATASHEET.md），但留言中可能仍有個人敘事，使用者依 OGDL 第二(二)點自負個資法責任。
- 引用／標示文字：對每一個採用的資料集，依顯名聲明格式寫為「<提供機關> 2026 <資料集名稱>（data.gov.tw 資料集 <ID>）此開放資料依政府資料開放授權條款 (Open Government Data License) 進行公眾釋出，使用者於遵守本條款各項規定之前提下，得利用之。政府資料開放授權條款：https://data.gov.tw/license」。完整清單如下。

### 3.1 採用的資料集（78 個，20,201 個問答對）

（表格由 `tools/convert_faq.py` 的 `build/faq/datasets.json` 產生；「原始列數」是檔案的實體列數，北區國稅局 25574 一列是一行文字，所以列數遠大於問答數。）

| 資料集 ID | 資料集名稱 | 提供機關 | 授權欄位 | 下載網址 | 擷取時間 (UTC) | 原始列數 | 採用問答數 |
|---|---|---|---|---|---|---|---|
| [129074](https://data.gov.tw/dataset/129074) | 臺北市市政網站整合平台之常見問答 | 臺北市政府資訊局 | 政府資料開放授權條款-第1版 | https://www.gov.taipei/OpenData.aspx?SN=8E47DBEDAB8AE0D9 ; https://data.taipei/api/dataset/203f1657-bb4a-45a7-b25f-279b63136645/resource/1e344a1f-b926-4f37-8d92-3862156262e9/download | 2026-10-31T18:38:21+00:00 | 8332 | 8227 |
| [11838](https://data.gov.tw/dataset/11838) | 1996內政服務熱線常見問題(QA) | 資訊服務司 | 政府資料開放授權條款-第1版 | https://opdadm.moi.gov.tw/api/v1/no-auth/resource/api/dataset/89040549-12D7-4137-873E-52FDC7C06158/resource/F31CBD8B-544D-46C2-804E-404F246C0D2B/download | 2026-10-31T18:38:31+00:00 | 2878 | 2863 |
| [24392](https://data.gov.tw/dataset/24392) | 農藥所民意信箱問答集 | 農業部 | 政府資料開放授權條款-第1版 | https://data.moa.gov.tw/Service/OpenData/TactriMbox.aspx?FOTT=CSV&IsTransData=1&UnitId=352 | 2026-10-31T18:36:43+00:00 | 9999 | 976 |
| [114846](https://data.gov.tw/dataset/114846) | 水產試驗所漁業問答 | 農業部 | 政府資料開放授權條款-第1版 | https://data.moa.gov.tw/Service/OpenData/TfrinRss/TfrinRss02.aspx?FOTT=CSV&IsTransData=1&UnitId=B71 | 2026-10-31T18:36:27+00:00 | 956 | 955 |
| [16414](https://data.gov.tw/dataset/16414) | 專利問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/050-104-001.csv | 2026-10-31T18:34:46+00:00 | 726 | 721 |
| [171525](https://data.gov.tw/dataset/171525) | 臺南市民服務平台常見問答 | 研究發展考核委員會 | 政府資料開放授權條款-第1版 | https://soa.tainan.gov.tw/Api/Service/Get/ed61e35c-48eb-4b7a-a75e-8d2fc6557199 | 2026-10-31T18:38:59+00:00 | 683 | 669 |
| [7301](https://data.gov.tw/dataset/7301) | 病蟲害診斷服務問答集 | 農業部 | 政府資料開放授權條款-第1版 | https://data.moa.gov.tw/Service/OpenData/FromM/blightdialoguedata.aspx?UnitId=022&FOTT=CSV&IsTransData=1 | 2026-10-31T18:36:39+00:00 | 662 | 632 |
| [9536](https://data.gov.tw/dataset/9536) | 高雄區農業改良場轄區常見農業相關問題(問答Q&A) | 農業部 | 政府資料開放授權條款-第1版 | https://data.moa.gov.tw/Service/OpenData/DataFileService.aspx?UnitId=115&FOTT=CSV&IsTransData=1 | 2026-10-31T18:36:06+00:00 | 350 | 349 |
| [22314](https://data.gov.tw/dataset/22314) | 專利商標電子服務問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://www.tipo.gov.tw/public/Data/data_output_8.xml | 2026-10-31T18:34:57+00:00 | 325 | 324 |
| [41245](https://data.gov.tw/dataset/41245) | 新竹科學園區管理局常見問答 | 國家科學及技術委員會新竹科學園區管理局 | 政府資料開放授權條款-第1版 | https://w3.sipa.gov.tw/OPENDATA/download.jsp?FileName=faq.csv | 2026-10-31T18:38:42+00:00 | 349 | 318 |
| [11024](https://data.gov.tw/dataset/11024) | 金管會民意信箱FAQ | 金融監督管理委員會 | 政府資料開放授權條款-第1版 | https://stat.fsc.gov.tw/api/v1/public/datasets/11024/export | 2026-10-31T18:38:37+00:00 | 277 | 275 |
| [45362](https://data.gov.tw/dataset/45362) | 新創圓夢網-創業常見問題 | 經濟部中小及新創企業署 | 政府資料開放授權條款-第1版 | https://startup.sme.gov.tw/home/upload/opendata/gov_faq_opendata.json | 2026-10-31T18:35:15+00:00 | 271 | 271 |
| [110972](https://data.gov.tw/dataset/110972) | 台灣糖業公司常見問答資料 | 台灣糖業股份有限公司 | 政府資料開放授權條款-第1版 | https://www.taisugar.com.tw/DownLoadDataRow.ashx?DataRow=12 | 2026-10-31T18:38:47+00:00 | 255 | 247 |
| [25574](https://data.gov.tw/dataset/25574) | 綜合所得稅Q&A | 財政部北區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbna.gov.tw/download/151c76f870b000009b95e2ff28860585_2 | 2026-10-31T18:33:20+00:00 | 1814 | 235 |
| [103298](https://data.gov.tw/dataset/103298) | 電子文書檔案服務中心-常見問題 | 國家發展委員會檔案管理局 | 政府資料開放授權條款-第1版 | https://www.archives.gov.tw/opendata/公文電子交換常見問題管理.csv | 2026-10-31T18:35:24+00:00 | 230 | 229 |
| [123084](https://data.gov.tw/dataset/123084) | 新北市政府稅捐稽徵處常見問答集 | 新北市政府財政局 | 政府資料開放授權條款-第1版 | https://data.ntpc.gov.tw/api/datasets/a9881b54-bce3-4f04-941d-900a52d21a01/csv/file | 2026-10-31T18:38:17+00:00 | 229 | 229 |
| [7656](https://data.gov.tw/dataset/7656) | 臺灣青年Fun眼世界→青年度假打工→常見問題 | 外交部 | 政府資料開放授權條款-第1版 | https://youthtaiwan.mofa.gov.tw/OpenData.aspx?SN=7A00624261B015BD | 2026-10-31T18:38:48+00:00 | 215 | 212 |
| [41446](https://data.gov.tw/dataset/41446) | 臺東區農業改良場常見問答集 | 農業部 | 政府資料開放授權條款-第1版 | https://data.moa.gov.tw/Service/OpenData/DataFileService.aspx?UnitId=B86&FOTT=CSV&IsTransData=1 | 2026-10-31T18:36:19+00:00 | 173 | 173 |
| [25520](https://data.gov.tw/dataset/25520) | 國稅問與答-營業稅 | 財政部南區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbsa.gov.tw/download/2c4249fc427342a1885f707ace33c159 | 2026-10-31T18:38:00+00:00 | 160 | 160 |
| [25472](https://data.gov.tw/dataset/25472) | 國稅問與答—稅捐稽徵法 | 財政部中區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbca.gov.tw/download/151b322d35e000007b7350ed6de4f59a_2 | 2026-10-31T18:33:32+00:00 | 142 | 141 |
| [175360](https://data.gov.tw/dataset/175360) | 臺鐵公司網站常見問答集 | 國營臺灣鐵路股份有限公司 | 政府資料開放授權條款-第1版 | https://ods.railway.gov.tw/tra-ods-web/ods/download/dataResource/8ae4cac39a2f41f7019a33f314150567 | 2026-10-31T18:38:51+00:00 | 133 | 132 |
| [9807](https://data.gov.tw/dataset/9807) | 畜產農民常見問題集 | 農業部 | 政府資料開放授權條款-第1版 | https://data.moa.gov.tw/Service/OpenData/DataFileService.aspx?UnitId=161&FOTT=CSV&IsTransData=1 | 2026-10-31T18:36:14+00:00 | 122 | 122 |
| [11442](https://data.gov.tw/dataset/11442) | 常見問題Q&A (財團法人住宅地震保險基金) | 金融監督管理委員會保險局 | 政府資料開放授權條款-第1版 | https://www.treif.org.tw/contents/H_service/H1OpenDataAll.ashx | 2026-10-31T18:38:39+00:00 | 125 | 103 |
| [14519](https://data.gov.tw/dataset/14519) | 常見問題Q&A(財團法人汽車交通事故特別補償基金) | 金融監督管理委員會保險局 | 政府資料開放授權條款-第1版 | https://www.mvacf.org.tw/UpFile/OtherFiles/mvacf_opendata20.csv | 2026-10-31T18:34:19+00:00 | 93 | 93 |
| [134971](https://data.gov.tw/dataset/134971) | 臺北市政府捷運工程局常見問答 | 臺北市政府捷運工程局 | 政府資料開放授權條款-第1版 | https://www.dorts.gov.taipei/OpenData.aspx?SN=FC64DCB68420D08A | 2026-10-31T18:38:20+00:00 | 178 | 90 |
| [25478](https://data.gov.tw/dataset/25478) | 國稅問與答—遺產稅 | 財政部中區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbca.gov.tw/download/151b323219600000fc546ffdb2b29905_2 | 2026-10-31T18:33:30+00:00 | 82 | 82 |
| [25452](https://data.gov.tw/dataset/25452) | 國稅問與答-特種貨物及勞務稅 | 財政部南區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbsa.gov.tw/download/accffccb3fd44ceda3c5d22a2e8ad8d7 ; https://www.ntbsa.gov.tw/download/e0a84adeaf184884af091094a164c79c | 2026-10-31T18:38:01+00:00 | 81 | 81 |
| [133047](https://data.gov.tw/dataset/133047) | 臺北市稅捐稽徵處常見問答集 | 臺北市稅捐稽徵處 | 政府資料開放授權條款-第1版 | https://data.taipei/api/dataset/2ab479d3-a115-431f-92de-a1a5c5dea5a0/resource/9cbd768f-d817-4828-80f3-8db11acf3f24/download | 2026-10-31T18:38:18+00:00 | 84 | 81 |
| [24107](https://data.gov.tw/dataset/24107) | 人民申請使用國有財產業務問答 | 財政部國有財產署 | 政府資料開放授權條款-第1版 | https://esvc.fnp.gov.tw/opendata/openDataMain/file?sourceId=565 | 2026-10-31T18:38:14+00:00 | 81 | 80 |
| [171425](https://data.gov.tw/dataset/171425) | GSN政府網際服務網_問與答 | 數位發展部 | 政府資料開放授權條款-第1版 | https://gsn.nat.gov.tw/file/GSN_QA.csv | 2026-10-31T18:35:41+00:00 | 59 | 59 |
| [172828](https://data.gov.tw/dataset/172828) | 公益創新徵案100問答集 | 數位發展部數位產業署 | 政府資料開放授權條款-第1版 | https://www-api.moda.gov.tw/OpenData/Files/14696 | 2026-10-31T18:35:48+00:00 | 59 | 58 |
| [94203](https://data.gov.tw/dataset/94203) | 技術司研發成果商業化研發團隊FAQ手冊 | 經濟部 | 政府資料開放授權條款-第1版 | https://www.moea.gov.tw/Mns/populace/content/wHandMenuFile.ashx?file_id=37832 | 2026-10-31T18:35:17+00:00 | 57 | 57 |
| [25595](https://data.gov.tw/dataset/25595) | 綜合所得稅扣除額資料查詢、下載及申報疑義Q&A | 財政部臺北國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbt.gov.tw/download/a01c4f46c4944dbd82b3ab0377cb6422 | 2026-10-31T18:33:23+00:00 | 54 | 54 |
| [25479](https://data.gov.tw/dataset/25479) | 國稅問與答—贈與稅 | 財政部中區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbca.gov.tw/download/151b323765d000006dfc52ff883dca8f_2 | 2026-10-31T18:33:31+00:00 | 51 | 51 |
| [123080](https://data.gov.tw/dataset/123080) | 捷運工程常見問題 | 新北市政府捷運工程局 | 政府資料開放授權條款-第1版 | https://data.ntpc.gov.tw/api/datasets/f21b1156-bd0f-4fb9-929b-c5fb5fd12c7d/csv/file | 2026-10-31T18:38:27+00:00 | 50 | 50 |
| [25590](https://data.gov.tw/dataset/25590) | 國稅問與答-營利事業所得稅 | 財政部臺北國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbt.gov.tw/download/235f96db98e245eab6a7764bbffc4192 | 2026-10-31T18:33:22+00:00 | 47 | 47 |
| [175294](https://data.gov.tw/dataset/175294) | 政府資料開放平臺常見問答(FAQ) | 數位發展部 | 政府資料開放授權條款-第1版 | https://www-api.moda.gov.tw/OpenData/Files/17486 | 2026-10-31T18:35:37+00:00 | 47 | 46 |
| [45909](https://data.gov.tw/dataset/45909) | 標檢局消費者Q&A | 經濟部標準檢驗局 | 政府資料開放授權條款-第1版 | https://safety.bsmi.gov.tw/wSite/public/Data/f6244329109369417.csv | 2026-10-31T18:38:40+00:00 | 43 | 43 |
| [35456](https://data.gov.tw/dataset/35456) | 發明專利加速審查作業方案問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/097-105-001.csv | 2026-10-31T18:34:49+00:00 | 40 | 40 |
| [43609](https://data.gov.tw/dataset/43609) | 公文及檔案管理資訊系統驗證常見問題 | 國家發展委員會檔案管理局 | 政府資料開放授權條款-第1版 | https://www.archives.gov.tw/opendata/公文及檔案管理資訊系統驗證常見問題.csv | 2026-10-31T18:35:29+00:00 | 39 | 39 |
| [11185](https://data.gov.tw/dataset/11185) | 存款保險問答集 | 中央存款保險股份有限公司 | 政府資料開放授權條款-第1版 | https://www.cdic.gov.tw/upload/opendata/存款保險問答集.csv | 2026-10-31T18:35:36+00:00 | 32 | 32 |
| [109938](https://data.gov.tw/dataset/109938) | 專利審查高速公路PPH問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/172-108-001.csv | 2026-10-31T18:35:10+00:00 | 32 | 32 |
| [145013](https://data.gov.tw/dataset/145013) | 國家發展委員會個資法問與答 | 國家發展委員會 | 政府資料開放授權條款-第1版 | https://ws.ndc.gov.tw/Download.ashx?u=LzAwMS9hZG1pbmlzdHJhdG9yLzEwL3JlbGZpbGUvNTc4MS8zNDg4Ni84ZTA2ZmZlYi1lM2JlLTRhZGQtOGY1Mi1jYTlmNjkzZTJhOGYuY3N2&n=5ZyL5a6255m85bGV5aeU5ZOh5pyD5YCL6LOH5rOV5ZWP6IiH562ULmNzdg%3d%3d&icon=..csv | 2026-10-31T18:35:49+00:00 | 30 | 30 |
| [16415](https://data.gov.tw/dataset/16415) | 新型專利技術報告問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/051-104-001.csv | 2026-10-31T18:34:53+00:00 | 26 | 26 |
| [123267](https://data.gov.tw/dataset/123267) | 新北市公職人員利益衝突迴避常見問答 | 新北市政府政風處 | 政府資料開放授權條款-第1版 | https://data.ntpc.gov.tw/api/datasets/bf2afa00-624d-4b10-989f-2fb098be91d6/csv/file | 2026-10-31T18:38:27+00:00 | 24 | 24 |
| [133599](https://data.gov.tw/dataset/133599) | 臺北市政府公務員廉政倫理規範問答輯 | 臺北市政府政風處 | 政府資料開放授權條款-第1版 | https://data.taipei/api/dataset/fb825ee7-c8d5-4acc-b6a5-34a7bf33a974/resource/94e9d2fd-e1ee-4810-9ec6-7c4192584909/download | 2026-10-31T18:38:23+00:00 | 24 | 24 |
| [35487](https://data.gov.tw/dataset/35487) | 公用事業開立電子發票疑義解答（Q&A） | 財政部南區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbsa.gov.tw/download/3866a2386303496dad39604f3733c821 | 2026-10-31T18:38:11+00:00 | 23 | 23 |
| [22320](https://data.gov.tw/dataset/22320) | 營業秘密問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/ot/064-104-001.csv | 2026-10-31T18:34:56+00:00 | 22 | 22 |
| [171427](https://data.gov.tw/dataset/171427) | 政府短網址服務_問與答 | 數位發展部 | 政府資料開放授權條款-第1版 | https://url.gov.tw/OpenData_url_QA.csv | 2026-10-31T18:35:42+00:00 | 22 | 22 |
| [175306](https://data.gov.tw/dataset/175306) | MyData平臺常見問答(FAQ) | 數位發展部 | 政府資料開放授權條款-第1版 | https://www-api.moda.gov.tw/OpenData/Files/17496 | 2026-10-31T18:35:40+00:00 | 21 | 21 |
| [22321](https://data.gov.tw/dataset/22321) | 網路服務提供者民事免責事由問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/cr/065-104-001.csv | 2026-10-31T18:34:54+00:00 | 20 | 20 |
| [30856](https://data.gov.tw/dataset/30856) | 申辦文件證明Q&A | 外交部領事事務局 | 政府資料開放授權條款-第1版 | https://www.boca.gov.tw/rss-43-1.xml | 2026-10-31T18:35:34+00:00 | 20 | 20 |
| [41562](https://data.gov.tw/dataset/41562) | 河川復育常見問答 | 經濟部水利署 | 政府資料開放授權條款-第1版 | https://opendata.wra.gov.tw/api/v2/37a17a3f-1787-47b5-a49f-4a14cdafc024?sort=_importdate asc&format=CSV | 2026-10-31T18:38:51+00:00 | 20 | 20 |
| [131592](https://data.gov.tw/dataset/131592) | 本會就醫服務-醫療保健服務Q&A | 國軍退除役官兵輔導委員會 | 政府資料開放授權條款-第1版 | https://www.vac.gov.tw/rss-2208-1.html | 2026-10-31T18:38:58+00:00 | 20 | 20 |
| [132072](https://data.gov.tw/dataset/132072) | 本會便民服務-常見問答 | 國軍退除役官兵輔導委員會 | 政府資料開放授權條款-第1版 | https://www.vac.gov.tw/rss-1798-1.html | 2026-10-31T18:38:57+00:00 | 20 | 20 |
| [34894](https://data.gov.tw/dataset/34894) | 環境部工程施工查核小組、問答集 | 環境部環境管理署 | 政府資料開放授權條款-第1版 | https://data.moenv.gov.tw/api/v2/ep_p_18?api_key=4c89a32a-a214-461b-bf29-30ff32a61a8a&limit=1000&sort=ImportDate desc&format=CSV | 2026-10-31T18:38:54+00:00 | 19 | 19 |
| [177465](https://data.gov.tw/dataset/177465) | 苗栗縣便民快e通-常見問題 | 數位研考處 | 政府資料開放授權條款-第1版 | https://webws.miaoli.gov.tw/Download.ashx?u=LzAwMS9VcGxvYWQvb3BlbmRhdGEvMjExMS8zMzk2NjM3YS0wNjM2LTQxM2EtODc0NC0yMDgzNDBiNzZiMjIuY3N2&n=6IuX5qCX57ij5L6%2f5rCR5b%2brZemAmi3luLjopovllY%2fpoYwuY3N2&icon=.csv | 2026-10-31T18:39:01+00:00 | 18 | 18 |
| [135234](https://data.gov.tw/dataset/135234) | 臺北市政府公職人員利益衝突迴避法問答輯 | 臺北市政府政風處 | 政府資料開放授權條款-第1版 | https://data.taipei/api/dataset/4b352e9e-5ed5-4e39-b69a-64ed15fb1df2/resource/de9a4721-c3cf-454e-9778-3f6f14f5e9bc/download | 2026-10-31T18:38:25+00:00 | 23 | 17 |
| [29196](https://data.gov.tw/dataset/29196) | 常用問答(FAQ)-行政救濟 | 財政部臺北國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbt.gov.tw/download/50bb0358cb2a48fc82fb3a06f376c497 | 2026-10-31T18:33:24+00:00 | 16 | 16 |
| [22322](https://data.gov.tw/dataset/22322) | 臺日優先權證明文件電子交換問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/066-104-001.csv | 2026-10-31T18:35:07+00:00 | 17 | 15 |
| [109937](https://data.gov.tw/dataset/109937) | 支援利用專利審查高速公路(TW-SUPA)問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/170-108-001.csv | 2026-10-31T18:35:11+00:00 | 14 | 14 |
| [171432](https://data.gov.tw/dataset/171432) | 政府專屬短碼簡訊平台_問與答 | 數位發展部 | 政府資料開放授權條款-第1版 | https://s.moda.gov.tw/8NUnZD4hu6UL | 2026-10-31T18:35:44+00:00 | 13 | 13 |
| [22318](https://data.gov.tw/dataset/22318) | 專利年費繳納通知之虛擬帳號機制問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/062-104-001.csv | 2026-10-31T18:34:55+00:00 | 12 | 12 |
| [57713](https://data.gov.tw/dataset/57713) | 財政部南區國稅局檔案應用常見問答集 | 財政部南區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbsa.gov.tw/download/a522743710e84dffa974b1894d084776 | 2026-10-31T18:38:12+00:00 | 12 | 12 |
| [171426](https://data.gov.tw/dataset/171426) | iTaiwan公共區域免費無線上網_問與答 | 數位發展部 | 政府資料開放授權條款-第1版 | https://itaiwan.gov.tw/file/iTaiwan_QA.csv | 2026-10-31T18:35:46+00:00 | 11 | 11 |
| [178736](https://data.gov.tw/dataset/178736) | 臺韓優先權證明文件電子交換問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/186-115-001.csv | 2026-10-31T18:35:08+00:00 | 13 | 11 |
| [22315](https://data.gov.tw/dataset/22315) | 專利師法問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/pt/059-104-001.csv | 2026-10-31T18:34:59+00:00 | 10 | 10 |
| [123139](https://data.gov.tw/dataset/123139) | 音樂授權實務問答集 | 經濟部智慧財產局 | 政府資料開放授權條款-第1版 | https://tiponet.tipo.gov.tw/datagov/cr/173-109-001.csv | 2026-10-31T18:35:14+00:00 | 10 | 10 |
| [124307](https://data.gov.tw/dataset/124307) | 新北市政府員工廉政倫理規範常見問答 | 新北市政府政風處 | 政府資料開放授權條款-第1版 | https://data.ntpc.gov.tw/api/datasets/4ddf3f87-4d0a-4df0-b263-fd08c913754e/csv/file | 2026-10-31T18:38:28+00:00 | 10 | 10 |
| [24108](https://data.gov.tw/dataset/24108) | 政府機關使用國有財產業務問答 | 財政部國有財產署 | 政府資料開放授權條款-第1版 | https://esvc.fnp.gov.tw/opendata/openDataMain/file?sourceId=566 | 2026-10-31T18:38:15+00:00 | 7 | 6 |
| [24109](https://data.gov.tw/dataset/24109) | 國有財產署其他業務問答 | 財政部國有財產署 | 政府資料開放授權條款-第1版 | https://esvc.fnp.gov.tw/opendata/openDataMain/file?sourceId=567 | 2026-10-31T18:38:16+00:00 | 6 | 6 |
| [24756](https://data.gov.tw/dataset/24756) | 軍教薪資所得課稅Q&A | 財政部高雄國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbk.gov.tw/download/cf04bda130ff4960814217fe4d6fd311 | 2026-10-31T18:38:03+00:00 | 6 | 6 |
| [175295](https://data.gov.tw/dataset/175295) | 政府資料標準平臺常見問答(FAQ) | 數位發展部 | 政府資料開放授權條款-第1版 | https://www-api.moda.gov.tw/OpenData/Files/17478 | 2026-10-31T18:35:39+00:00 | 6 | 6 |
| [39487](https://data.gov.tw/dataset/39487) | 國家發展委員會強化創新創業國際鏈結補助作業要點問答集 | 國家發展委員會 | 政府資料開放授權條款-第1版 | https://ws.ndc.gov.tw/Download.ashx?u=LzAwMS9hZG1pbmlzdHJhdG9yLzEwL3JlbGZpbGUvNTc4MS8yNjI3OC8wNGE2ZmFhZS1jNTg2LTQwZWUtOTZjNi00OGZmOWZmZmRhOGUuY3N2&n=5ZyL5a6255m85bGV5aeU5ZOh5pyD5by35YyW5Ym15paw5Ym15qWt5ZyL6Zqb6Y%2bI57WQ6KOc5Yqp5L2c5qWt6KaB6bue5ZWP562U6ZuGLmNzdg%3d%3d&icon=..csv | 2026-10-31T18:35:51+00:00 | 5 | 5 |
| [173229](https://data.gov.tw/dataset/173229) | 電信事業申請核配衛星通信用無線電頻率Q&A | 數位發展部 | 政府資料開放授權條款-第1版 | https://www-api.moda.gov.tw/OpenData/Files/14724 | 2026-10-31T18:35:47+00:00 | 5 | 5 |
| [25188](https://data.gov.tw/dataset/25188) | 產業創新條例Q&A | 財政部南區國稅局 | 政府資料開放授權條款-第1版 | https://www.ntbsa.gov.tw/download/b1023c2b222b480bbd67121a2eca3935 | 2026-10-31T18:38:13+00:00 | 4 | 4 |
| [22201](https://data.gov.tw/dataset/22201) | 內政部建築研究所材料實驗中心常見問答集 | 內政部建築研究所 | 政府資料開放授權條款-第1版 | https://www.lab.abri.gov.tw/OpenData.aspx?SN=6BCE501F1EFDFAD7 | 2026-10-31T18:38:33+00:00 | 3 | 3 |
| [23044](https://data.gov.tw/dataset/23044) | 內政部建築研究所風雨風洞實驗室常見問題與解答 | 內政部建築研究所 | 政府資料開放授權條款-第1版 | https://www.lab.abri.gov.tw/OpenData.aspx?SN=5766DED1E704A6EF | 2026-10-31T18:38:34+00:00 | 2 | 2 |

### 3.2 未採用的資料集（39 個）

| 資料集 ID | 資料集名稱 | 提供機關 | 未採用原因 |
|---|---|---|---|
| [7783](https://data.gov.tw/dataset/7783) | 國家科學及技術委員會專題研究計畫Q&A問答資料集清單 | 國家科學及技術委員會 | skipped: no file downloaded |
| [10037](https://data.gov.tw/dataset/10037) | 自由經濟示範區開放法人律師事務所問答集 | 法務部檢察司 | skipped: no question/answer columns detected |
| [10547](https://data.gov.tw/dataset/10547) | 國立海洋生物博物館參觀咨詢Q&A | 國立海洋生物博物館 | skipped: malformed CSV export (JSON fragments inside the Source column, 350/352 rows empty) |
| [11732](https://data.gov.tw/dataset/11732) | 金融聯合徵信中心常見問答 | 金融監督管理委員會銀行局 | skipped: no question/answer columns detected |
| [14148](https://data.gov.tw/dataset/14148) | 法務部國家賠償法問答 | 法務部法律事務司 | skipped: no question/answer columns detected |
| [14631](https://data.gov.tw/dataset/14631) | 法務部行政機關文書送達問答手冊 | 法務部法律事務司 | skipped: no question/answer columns detected |
| [14913](https://data.gov.tw/dataset/14913) | 跨國移交受刑人法適用常見問題 | 法務部國際及兩岸法律司 | skipped: no question/answer columns detected |
| [14937](https://data.gov.tw/dataset/14937) | 國際及兩岸司法互助常見問題-大陸地區人身自由受限制法律規範參考 | 法務部國際及兩岸法律司 | skipped: no question/answer columns detected |
| [15008](https://data.gov.tw/dataset/15008) | 國際及兩岸司法互助常見問題其他類常見問題 | 法務部國際及兩岸法律司 | skipped: no question/answer columns detected |
| [15029](https://data.gov.tw/dataset/15029) | 國際及兩岸司法互助常見問題-國際類 | 法務部國際及兩岸法律司 | skipped: no question/answer columns detected |
| [15110](https://data.gov.tw/dataset/15110) | 國際及兩岸司法互助常見問題-兩岸類 | 法務部國際及兩岸法律司 | skipped: no question/answer columns detected |
| [23017](https://data.gov.tw/dataset/23017) | 法務部政府資訊公開法問答暨解釋彙編 | 法務部法律事務司 | skipped: no question/answer columns detected |
| [23033](https://data.gov.tw/dataset/23033) | 法務部個人資料保護專區「個資法問與答」(依年季分) | 法務部法律事務司 | skipped: no question/answer columns detected |
| [23058](https://data.gov.tw/dataset/23058) | 內政部建築研究所防火實驗中心問答集 | 內政部建築研究所 | skipped: no question/answer columns detected |
| [24548](https://data.gov.tw/dataset/24548) | 法務部行政執行署全球資訊網_為民服務-常見問題 | 法務部行政執行署 | skipped: no question/answer columns detected |
| [24687](https://data.gov.tw/dataset/24687) | 國稅問與答-貨物稅 | 財政部高雄國稅局 | skipped: no question/answer columns detected |
| [24688](https://data.gov.tw/dataset/24688) | 國稅問與答-期貨交易稅 | 財政部高雄國稅局 | skipped: no question/answer columns detected |
| [24689](https://data.gov.tw/dataset/24689) | 國稅問與答-菸酒稅 | 財政部高雄國稅局 | skipped: no question/answer columns detected |
| [24691](https://data.gov.tw/dataset/24691) | 國稅問與答-證券交易稅 | 財政部高雄國稅局 | skipped: no question/answer columns detected |
| [24755](https://data.gov.tw/dataset/24755) | 綜合所得稅結算申報扣除額疑義解答(Q&A) | 財政部高雄國稅局 | skipped: no question/answer columns detected |
| [40126](https://data.gov.tw/dataset/40126) | 內政部移民署常見問題 | 內政部移民署 | skipped: no question/answer columns detected |
| [40478](https://data.gov.tw/dataset/40478) | 國家科學及技術委員會補助全國學術性團體辦理學術推廣活動計畫Q&A問答資料集 | 國家科學及技術委員會 | skipped: no file downloaded |
| [46615](https://data.gov.tw/dataset/46615) | 常見問答 | 總統府 | skipped: no question/answer columns detected |
| [58960](https://data.gov.tw/dataset/58960) | 臺中區農業改良場常見問答 | 農業部 | skipped: no question/answer columns detected |
| [70606](https://data.gov.tw/dataset/70606) | 有關「律師辦理防制洗錢確認身分保存交易紀錄及申報可疑交易作業辦法」問答集 | 法務部檢察司 | skipped: no question/answer columns detected |
| [70607](https://data.gov.tw/dataset/70607) | 有關「重要政治性職務之人與其家庭成員及有密切關係之人範圍認定標準」問答集 | 法務部檢察司 | skipped: no question/answer columns detected |
| [70610](https://data.gov.tw/dataset/70610) | 律師辦理防制洗錢作業-流程圖、問答集 | 法務部檢察司 | skipped: no question/answer columns detected |
| [70611](https://data.gov.tw/dataset/70611) | 洗錢防制法新制施行對民眾影響問答集 | 法務部檢察司 | skipped: no question/answer columns detected |
| [70613](https://data.gov.tw/dataset/70613) | 資恐防制法之銀行實務問答集 | 法務部檢察司 | skipped: no question/answer columns detected |
| [73174](https://data.gov.tw/dataset/73174) | 臺紐經濟合作協定問答集 | 農業部 | skipped: no question/answer columns detected |
| [73175](https://data.gov.tw/dataset/73175) | 海峽兩岸服務貿易協議-農業問答集 | 農業部 | skipped: no question/answer columns detected |
| [73176](https://data.gov.tw/dataset/73176) | 臺星經濟夥伴協定問答集 | 農業部 | skipped: no question/answer columns detected |
| [152348](https://data.gov.tw/dataset/152348) | 行政院主計總處修編經費結報常見疑義問答集 | 法務部會計處 | skipped: no question/answer columns detected |
| [159970](https://data.gov.tw/dataset/159970) | 行政院主計總處編訂國內出差以機關所在地為交通費報支起點問答集 | 法務部會計處 | skipped: no question/answer columns detected |
| [162605](https://data.gov.tw/dataset/162605) | 智權知識問答集 | 經濟部智慧財產局 | skipped: no question/answer columns detected |
| [163027](https://data.gov.tw/dataset/163027) | 臺北市社會福利常見問答 | 臺北市政府社會局 | skipped: no question/answer columns detected |
| [168286](https://data.gov.tw/dataset/168286) | 行政院主計總處訂定電子化報支問答集 | 法務部會計處 | skipped: no question/answer columns detected |
| [168329](https://data.gov.tw/dataset/168329) | 法務部科技設備監控問答 | 法務部保護司 | skipped: no question/answer columns detected |
| [174944](https://data.gov.tw/dataset/174944) | 勞動基準法與勞工退休準備金常見問答集 | 新北市政府勞工局 | skipped: no question/answer columns detected |

---

## 4. 中文維基百科段落與 Cohere Embed v3 向量

- 來源：Hugging Face 資料集 `Cohere/wikipedia-2023-11-embed-multilingual-v3`（現已改名並自動轉向 `CohereLabs/wikipedia-2023-11-embed-multilingual-v3`），config `zh`，revision `ade45fb52bd549f5e8c065636fe4160a43c2af36`（lastModified 2026-03-25）。
- 取得檔案：`zh/0000.parquet`、`zh/0001.parquet`（各 100,000 列，共 200,000 列；整個 zh 子集有 28 個 parquet、2,775,260 列，只下載需要的兩個）與 `README.md`，存於 `eval/raw/cohere-wiki-zh/`。
- 資料卡內容（節錄）：

  > This dataset contains the wikimedia/wikipedia dataset dump from 2023-11-01 from Wikipedia in all 300+ languages.
  > The individual articles have been chunked and embedded with the state-of-the-art multilingual Cohere Embed V3 embedding model. This enables an easy way to semantically search across all of Wikipedia or to use it as a knowledge source for your RAG application. In total is it close to 250M paragraphs / embeddings.

- **文字的授權**：資料卡本身沒有授權欄位，但明示文字來自 `wikimedia/wikipedia` 的 2023-11-01 dump。`wikimedia/wikipedia` 資料卡（<https://huggingface.co/datasets/wikimedia/wikipedia>）的授權欄位為 `cc-by-sa-3.0` 與 `gfdl`，Licensing Information 原文：

  > All original textual content is licensed under the GNU Free Documentation License (GFDL) and the Creative Commons Attribution-Share-Alike 3.0 License. Some text may be available only under the Creative Commons license; see their Terms of Use for details. Text written by some authors may be released under additional licenses or into the public domain.

  維基媒體基金會使用條款自 2023-06-07 起改採 CC BY-SA 4.0，2023-11-01 的 dump 含新舊修訂，因此標為「CC BY-SA 3.0／4.0 + GFDL」。文字可再散布，條件是標示來源與相同方式分享。
- **向量的授權**：資料卡的 YAML 只有 `configs`（323 個語言設定），沒有 `license` 欄位；Hugging Face API 的 `cardData` 也沒有 `license`；全文找不到 license、redistribution 等字樣（以 `grep -i licen` 驗證）。也就是**沒有任何明示授權**涵蓋 Cohere 計算出來的向量。
  - 結論：**向量不可再散布；只留在本機（`eval/vectors/`），本資料集只提供重建腳本**（`tools/wiki_download.py` + `tools/convert_wiki.py`，見 `eval/README.md`）。`MANIFEST.sha256` 不涵蓋 `vectors/`。
- 驗證日期：2026-11-01
- 引用／標示文字：

  > 干擾語料 `corpus/wiki-zh.passages.jsonl` 的文字取自中文維基百科（維基媒體 2023-11-01 dump，經 CohereLabs/wikipedia-2023-11-embed-multilingual-v3 切段），依 CC BY-SA 3.0／4.0 與 GFDL 授權；每一列都保留原始條目網址（`url`）。Cohere Embed v3 向量不隨本資料集散布。
