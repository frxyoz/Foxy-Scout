import {test,expect,Page} from '@playwright/test';
import {readFileSync} from 'node:fs';

const fixture=JSON.parse(readFileSync('tests/fixtures/ui.json','utf8'));
async function setup(page:Page,data=fixture){
 await page.route('**/__scout_fixture',route=>route.fulfill({json:data}));
 await page.addInitScript(()=>{
  (window as any).__exports=[];
  (window as any).__TAURI_INTERNALS__={invoke:async(command:string,args:any)=>{
   if(command==='recent_saves'||command==='list_saves')return ['/fixtures/example.fm'];
   if(command==='choose_save')return '/fixtures/example.fm';
   if(command==='load_save')return fetch('/__scout_fixture').then(r=>r.json());
   if(command==='load_preferences')return null;
   if(command==='role_report')return {current:[],potential:[]};
   if(command==='export_csv'){(window as any).__exports.push(args);return '/fixtures/export.csv';}
   if(command==='quit_app')return;
   throw new Error('Unexpected command '+command);
  }};
 });
 await page.goto('/');
 await page.getByRole('button',{name:'Load save',exact:true}).click();
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
}
const rows=(page:Page)=>page.locator('.results tbody tr[aria-label]');

test('positions follow a pitch and country follows position in the player table',async({page})=>{
 await page.addInitScript(()=>localStorage.setItem('foxy-columns-v2',JSON.stringify(['Club','Age','CA','PA','Diff','BestPos','MarketValue','SaleValue','ValueDifference'])));
 await setup(page);
 const positions=page.locator('.position-choices');
 const box=async(name:string)=>(await positions.getByRole('button',{name,exact:true}).boundingBox())!;
 const st=await box('ST'),aml=await box('AML'),amc=await box('AMC'),amr=await box('AMR'),mc=await box('MC'),dm=await box('DM'),dc=await box('DC'),gk=await box('GK');
 expect(st.y).toBeLessThan(aml.y);
 expect(aml.y).toBe(amc.y);expect(amc.y).toBe(amr.y);
 expect(aml.x).toBeLessThan(amc.x);expect(amc.x).toBeLessThan(amr.x);
 expect(amc.y).toBeLessThan(mc.y);expect(mc.y).toBeLessThan(dm.y);expect(dm.y).toBeLessThan(dc.y);expect(dc.y).toBeLessThan(gk.y);
 expect(st.x).toBe(gk.x);expect(st.x).toBe(amc.x);
 await expect(positions.getByRole('button')).toHaveCount(14);
 const headings=await page.locator('.results thead th button').allTextContents();
 const position=headings.findIndex(heading=>heading.includes('Position'));
 expect(headings[position+1]).toContain('Country');
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await page.getByText('Keyboard shortcuts',{exact:true}).first().click();
 await page.getByLabel('Show keybind bar',{exact:true}).uncheck();
 await page.keyboard.press('Escape');
 await expect(page.getByRole('navigation',{name:'Keyboard shortcuts',exact:true})).toHaveCount(0);
 await page.keyboard.press('?');
 await expect(page.getByRole('dialog')).toBeVisible();
 await page.keyboard.press('Escape');
});
const saved=(page:Page)=>page.locator('details').filter({has:page.locator('summary').filter({hasText:/^Saved searches/})});
async function openSaved(page:Page){
 const details=saved(page);
 if(await details.getAttribute('open')===null)await details.locator('summary').click();
 return details;
}

test('search Enter applies filters and shortcuts respect typing in both workspaces',async({page})=>{
 await setup(page);
 await page.locator('body').click({position:{x:800,y:50}});
 await page.keyboard.press('/');
 const search=page.getByLabel('Search players',{exact:true});
 await expect(search).toBeFocused();
 await search.fill('Alex');
 await search.press('Enter');
 await expect(rows(page)).toHaveCount(1);
 await expect(page.locator('.pending-label')).toHaveCount(0);
 await search.fill('j/k?');
 await search.press('Alt+s');
 await expect(search).toHaveValue('j/k?');
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
 await expect(page.getByRole('dialog')).toHaveCount(0);
 await search.blur();
 await page.keyboard.press('Alt+s');
 await expect(page.getByRole('heading',{name:'Staff scouting',exact:true})).toBeVisible();
 await page.keyboard.press('Control+f');
 const staffSearch=page.getByLabel('Search staff',{exact:true});
 await expect(staffSearch).toBeFocused();
 await staffSearch.fill('Example');
 await staffSearch.press('Enter');
 await expect(rows(page)).toHaveCount(1);
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open Example Coach');
 await staffSearch.blur();
 await page.keyboard.press('Alt+p');
 await expect(search).toHaveValue('j/k?');
});

test('keyboard browsing opens filtered profiles and returns to the list',async({page})=>{
 await setup(page);
 const search=page.getByLabel('Search players',{exact:true});
 await search.focus();
 await search.press('ArrowDown');
 await expect(rows(page).first()).toBeFocused();
 await page.keyboard.press('j');
 await expect(rows(page).nth(1)).toBeFocused();
 await page.keyboard.press('k');
 await expect(rows(page).first()).toBeFocused();
 const first=(await rows(page).first().getAttribute('aria-label'))!.replace(/^Open /,'');
 const second=(await rows(page).nth(1).getAttribute('aria-label'))!.replace(/^Open /,'');
 await page.keyboard.press('Space');
 await expect(page.getByRole('heading',{name:first,exact:true})).toBeVisible();
 await page.keyboard.press('Alt+ArrowRight');
 await expect(page.getByRole('heading',{name:second,exact:true})).toBeVisible();
 await page.keyboard.press('Alt+ArrowLeft');
 await expect(page.getByRole('heading',{name:first,exact:true})).toBeVisible();
 await page.keyboard.press('Escape');
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
});

test('plain Enter applies filters from the page and a result row without opening a report',async({page})=>{
 await setup(page);
 await page.getByLabel('Search players',{exact:true}).fill('Alex');
 await page.getByLabel('Search players',{exact:true}).blur();
 await page.keyboard.press('Enter');
 await expect(rows(page)).toHaveCount(1);
 await expect(page.locator('.pending-label')).toHaveCount(0);
 await page.getByLabel('Search players',{exact:true}).fill('Jo');
 await rows(page).first().focus();
 await page.keyboard.press('Enter');
 await expect(page.getByRole('heading',{name:'Player scouting',exact:true})).toBeVisible();
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open Jo Midfielder');
 await rows(page).first().focus();
 await page.keyboard.press('Space');
 await expect(page.getByRole('heading',{name:'Jo Midfielder',exact:true})).toBeVisible();
});

test('row navigation crosses virtual windows and supports Home End and paging',async({page})=>{
 const data=structuredClone(fixture);
 data.players=Array.from({length:200},(_,i)=>({...fixture.players[0],UID:3000+i,Name:`Keyboard ${String(i).padStart(3,'0')}`}));
 await setup(page,data);
 await page.locator('.results thead th').first().getByRole('button').click();
 await page.getByLabel('Search players',{exact:true}).press('ArrowDown');
 await expect(page.getByRole('row',{name:'Open Keyboard 000',exact:true})).toBeFocused();
 await page.keyboard.press('End');
 await expect(page.getByRole('row',{name:'Open Keyboard 199',exact:true})).toBeFocused();
 await page.keyboard.press('Home');
 await expect(page.getByRole('row',{name:'Open Keyboard 000',exact:true})).toBeFocused();
 await page.keyboard.press('PageDown');
 await expect(page.getByRole('row',{name:'Open Keyboard 000',exact:true})).not.toBeFocused();
 await page.keyboard.press('Home');
 await expect(page.getByRole('row',{name:'Open Keyboard 000',exact:true})).toBeFocused();
 expect(await rows(page).count()).toBeLessThan(80);
});

test('table shortcuts sort export and compare, with discoverable keyboard help',async({page})=>{
 await setup(page);
 await expect(page.getByRole('navigation',{name:'Keyboard shortcuts',exact:true})).toBeVisible();
 await page.locator('body').click({position:{x:800,y:50}});
 await page.keyboard.press('Alt+1');
 const nameHeader=page.locator('.results thead th').first();
 await expect(nameHeader).toHaveAttribute('aria-sort','ascending');
 await page.keyboard.press('Alt+0');
 await expect(nameHeader).toHaveAttribute('aria-sort','descending');
 await page.keyboard.press('Alt+1');
 await expect(nameHeader).toHaveAttribute('aria-sort','ascending');
 await page.keyboard.press('Alt+e');
 await expect(page.getByRole('button',{name:'Save CSV',exact:true})).toBeVisible();
 await page.getByRole('button',{name:'Save CSV',exact:true}).click();
 expect(await page.evaluate(()=>(window as any).__exports.length)).toBe(1);
 await page.keyboard.press('Alt+c');
 await expect(page.getByLabel('Compare',{exact:true})).toBeChecked();
 await rows(page).nth(0).click();
 await rows(page).nth(1).click();
 await page.keyboard.press('Alt+Enter');
 await expect(page.locator('.comparison')).toBeVisible();
 await page.keyboard.press('Escape');
 await page.keyboard.press('?');
 await expect(page.getByRole('dialog')).toContainText('Keyboard shortcuts');
 await page.keyboard.press('Escape');
 await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('saved searches capture unapplied filters and keep player and staff entries independent',async({page})=>{
 await setup(page);
 await page.getByLabel('Search players',{exact:true}).fill('Alex');
 await page.keyboard.press('Control+s');
 const panel=saved(page);
 await expect(panel.getByLabel('Search name',{exact:true})).toBeFocused();
 await panel.getByLabel('Search name',{exact:true}).fill('Favorites');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await page.getByRole('button',{name:'Reset filters',exact:true}).click();
 await expect(rows(page)).toHaveCount(6);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption({label:'Favorites'});
 await panel.getByRole('button',{name:'Load search',exact:true}).click();
 await expect(page.getByLabel('Search players',{exact:true})).toHaveValue('Alex');
 await expect(rows(page)).toHaveCount(1);
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open Alex [Young]');
 await page.getByRole('button',{name:'Staff',exact:true}).click();
 await page.getByLabel('Search staff',{exact:true}).fill('Example');
 await openSaved(page);
 await panel.getByLabel('Search name',{exact:true}).fill('Favorites');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await page.reload();
 await page.getByRole('button',{name:'Load save',exact:true}).click();
 await openSaved(page);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption({label:'Favorites'});
 await panel.getByRole('button',{name:'Load search',exact:true}).click();
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open Alex [Young]');
 await page.getByRole('button',{name:'Staff',exact:true}).click();
 await openSaved(page);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption({label:'Favorites'});
 await panel.getByRole('button',{name:'Load search',exact:true}).click();
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open Example Coach');
});

test('saved searches restore table layout and sort, and support update rename delete and validation',async({page})=>{
 await setup(page);
 await page.getByLabel('Table view',{exact:true}).selectOption('Technical');
 await page.locator('.results thead th').first().getByRole('button').click();
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await page.getByLabel('Currency',{exact:true}).selectOption('USD');
 await page.getByLabel('USD per €1',{exact:true}).fill('1.4');
 await page.getByLabel('USD per €1',{exact:true}).blur();
 await page.keyboard.press('Escape');
 const panel=await openSaved(page);
 await panel.getByLabel('Search name',{exact:true}).fill('Technical shortlist');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await page.getByLabel('Search players',{exact:true}).fill('Jo');
 await panel.getByRole('button',{name:'Update search',exact:true}).click();
 await panel.getByLabel('Search name',{exact:true}).fill('Midfield');
 await panel.getByRole('button',{name:'Rename search',exact:true}).click();
 await page.getByRole('button',{name:'Reset filters',exact:true}).click();
 await page.getByLabel('Table view',{exact:true}).selectOption('Overview');
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await page.getByLabel('Currency',{exact:true}).selectOption('EUR');
 await page.getByLabel('USD per €1',{exact:true}).fill('1.1127');
 await page.getByLabel('USD per €1',{exact:true}).blur();
 await page.keyboard.press('Escape');
 await panel.getByLabel('Saved searches',{exact:true}).selectOption({label:'Midfield'});
 await panel.getByRole('button',{name:'Load search',exact:true}).click();
 await expect(page.getByLabel('Search players',{exact:true})).toHaveValue('Jo');
 await expect(page.getByLabel('Table view',{exact:true})).toHaveValue('Technical');
 await expect(page.locator('.results thead th').first()).toHaveAttribute('aria-sort','ascending');
 await expect(rows(page)).toHaveCount(1);
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await expect(page.getByLabel('Currency',{exact:true})).toHaveValue('USD');
 await expect(page.getByLabel('USD per €1',{exact:true})).toHaveValue('1.4');
 await page.keyboard.press('Escape');
 await expect(page.locator('.column-filters')).toHaveAttribute('open','');
 await page.getByRole('button',{name:'+ Add condition',exact:true}).click();
 await expect(panel.getByRole('button',{name:'Update search',exact:true})).toBeDisabled();
 await panel.getByLabel('Search name',{exact:true}).fill('Invalid');
 await expect(panel.getByRole('button',{name:'Save search',exact:true})).toBeDisabled();
 await panel.getByRole('button',{name:'Delete search',exact:true}).click();
 await expect(panel.getByLabel('Saved searches',{exact:true}).getByRole('option',{name:'Midfield',exact:true})).toHaveCount(0);
});

test('choosing a saved search immediately restores its filters and results',async({page})=>{
 await setup(page);
 await expect(saved(page)).toHaveAttribute('open','');
 await expect(page.getByRole('button',{name:'Apply filters',exact:true})).toBeInViewport();
 await page.getByLabel('Search players',{exact:true}).fill('Alex');
 const panel=await openSaved(page);
 await panel.getByLabel('Search name',{exact:true}).fill('Young shortlist');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await page.getByRole('button',{name:'Reset filters',exact:true}).click();
 await expect(rows(page)).toHaveCount(6);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption('');
 await panel.getByLabel('Saved searches',{exact:true}).selectOption({label:'Young shortlist'});
 await expect(page.getByLabel('Search players',{exact:true})).toHaveValue('Alex');
 await expect(rows(page)).toHaveCount(1);
 await expect(panel.getByRole('status')).toHaveText('Loaded “Young shortlist”.');
});

test('built-in youth search applies immediately, survives reload, and remains immutable',async({page})=>{
 const data=structuredClone(fixture);
 const youth={...data.players[0],Age:16,PA:180,ContractType:'Youth',ProfessionalContractSigned:false};
 data.players=[{...youth,UID:301,Name:'Eligible Youth'},
  {...youth,UID:302,Name:'Signed Future Pro',ProfessionalContractSigned:true},
  {...youth,UID:303,Name:'Unknown Terms',ProfessionalContractSigned:null},
  {...youth,UID:304,Name:'Younger Prospect',Age:15,PA:190},
  {...youth,UID:305,Name:'Older Youth',Age:17},
  {...youth,UID:306,Name:'Lower Potential',PA:140}];
 await setup(page,data);
 const panel=await openSaved(page);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption('builtin-youth-before-pro');
 await expect(rows(page)).toHaveCount(3);
 await expect(rows(page).filter({hasText:'Unknown Terms'}).getByRole('cell',{name:'Unknown',exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:'Remove filter: Professional contract signed is No or unknown',exact:true})).toBeVisible();
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open Younger Prospect');
 for(const name of ['Update search','Rename search','Delete search'])await expect(panel.getByRole('button',{name,exact:true})).toBeDisabled();
 await panel.getByLabel('Search name',{exact:true}).fill('My youth search');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await expect(panel.getByRole('button',{name:'Delete search',exact:true})).toBeEnabled();
 await page.screenshot({path:'test-results/youth-search.png',fullPage:true});
 await page.reload();await page.getByRole('button',{name:'Load save',exact:true}).click();
 await saved(page).getByLabel('Saved searches',{exact:true}).selectOption('builtin-youth-before-pro');
 await expect(rows(page)).toHaveCount(3);
 await page.getByRole('button',{name:'Staff',exact:true}).click();
 await expect(saved(page).getByRole('option',{name:'Youth prospects before professional terms',exact:true})).toHaveCount(0);
});

test('staff current role and preferred roles apply, save, reset and export independently',async({page})=>{
 const data=structuredClone(fixture);
 data.staff=[{...data.staff[0],Role:'Coach',PreferredRoles:'Manager',RolePreference_Manager:20},
  {...data.staff[0],uid:201,name:'Other Coach',Role:'Coach',PreferredRoles:'Scout',RolePreference_Manager:10},
  {...data.staff[0],uid:202,name:'Unknown Coach',Role:null,PreferredRoles:null}];
 await setup(page,data);
 await page.getByRole('button',{name:'Staff',exact:true}).click();
 const current=page.locator('fieldset').filter({has:page.locator('legend').getByText('Current role',{exact:true})});
 const preferred=page.locator('fieldset').filter({has:page.locator('legend').getByText('Preferred role',{exact:true})});
 await current.locator('summary').click();await current.getByLabel('Coach',{exact:true}).check();
 await preferred.locator('summary').click();await preferred.getByLabel('Manager',{exact:true}).check();
 await page.getByRole('button',{name:'Apply staff filters',exact:true}).click();
 await expect(rows(page)).toHaveCount(1);
 await expect(rows(page).first()).toContainText('Manager');
 const panel=await openSaved(page);await panel.getByLabel('Search name',{exact:true}).fill('Future managers');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await page.getByRole('button',{name:'Reset staff filters',exact:true}).click();
 await expect(rows(page)).toHaveCount(3);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption('');
 await panel.getByLabel('Saved searches',{exact:true}).selectOption({label:'Future managers'});
 await expect(rows(page)).toHaveCount(1);
 await page.screenshot({path:'test-results/staff-role-search.png',fullPage:true});
 await page.getByRole('button',{name:'Export CSV',exact:true}).click();
 await page.getByRole('dialog').getByRole('button',{name:'Save CSV',exact:true}).click();
 const exports=await page.evaluate(()=>(window as any).__exports);
 expect(exports[0].contents).toContain('Example Coach');
 expect(exports[0].contents).not.toContain('Other Coach');
 await page.getByRole('button',{name:'Remove filter: Current role: Coach',exact:true}).click();
 await page.getByRole('button',{name:'Remove filter: Preferred role: Manager',exact:true}).click();
 await expect(rows(page)).toHaveCount(3);
});

test('contract columns follow applied youth filters and migrate out of the default layout',async({page})=>{
 await page.addInitScript(()=>localStorage.setItem('foxy-columns-v3',JSON.stringify(['Club','PA','ContractType','ProfessionalContractSigned'])));
 await setup(page);
 const heading=(text:string)=>page.locator('.results thead').getByRole('columnheader').filter({hasText:text});
 await expect(heading('Contract type')).toHaveCount(0);
 const panel=await openSaved(page);
 await panel.getByLabel('Saved searches',{exact:true}).click();
 const popup=page.locator('[data-scout-menu]');
 await expect(popup).toBeVisible();
 await expect(popup).not.toContainText('—');
 await popup.getByRole('option',{name:'Youth prospects before professional terms',exact:true}).click();
 await expect(popup).toHaveCount(0);
 await expect(heading('Contract type')).toHaveCount(1);
 await expect(heading('Professional contract signed')).toHaveCount(1);
 await page.getByRole('button',{name:'Reset filters',exact:true}).click();
 await expect(heading('Contract type')).toHaveCount(0);
 await expect(heading('Professional contract signed')).toHaveCount(0);
 await expect(page.locator('select:not(.scout-select)')).toHaveCount(0);
});

test('custom column menus provide categories, compact choices, search and keyboard selection',async({page})=>{
 await setup(page);
 await page.getByRole('button',{name:'+ Add condition',exact:true}).click();
 const column=page.getByLabel('Condition 1 column',{exact:true});
 await column.click();
 const popup=page.locator('[data-scout-menu]');
 await expect(popup.getByRole('navigation',{name:'Column categories'})).toBeVisible();
 await popup.getByRole('button',{name:'Mental',exact:true}).click();
 await expect(popup.getByRole('button',{name:'Mental',exact:true})).toHaveAttribute('aria-pressed','true');
 await expect(popup.getByRole('button',{name:'All',exact:true})).toHaveAttribute('aria-pressed','false');
 await expect(popup.getByRole('option',{name:'Concentration',exact:true})).toBeVisible();
 await expect(popup.getByRole('option',{name:'Acceleration',exact:true})).toHaveCount(0);
 const box=(await popup.boundingBox())!;
 expect(box.width).toBeGreaterThan(box.height);
 expect(box.height).toBeLessThanOrEqual(390);
 await page.screenshot({path:'test-results/custom-column-menu.png',fullPage:false});
 const search=popup.getByRole('searchbox');
 await search.fill('consistency');
 await expect(popup.getByRole('option')).toHaveCount(1);
 await search.press('ArrowDown');await page.keyboard.press('Enter');
 await expect(column).toHaveValue('Consis');
 await expect(column).toBeFocused();
 await expect(popup).toHaveCount(0);
 await column.press('Space');
 await popup.getByRole('searchbox').fill('nothing matches this');
 await expect(popup.getByRole('status')).toContainText('No matching options');
 await page.keyboard.press('Escape');await expect(column).toBeFocused();
 await column.press('Alt+ArrowDown');await expect(popup).toBeVisible();
 await page.keyboard.press('Escape');
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await page.getByLabel('Appearance',{exact:true}).click();
 await popup.getByRole('option',{name:'Dark',exact:true}).click();
 await expect(page.getByLabel('Appearance',{exact:true})).toHaveValue('dark');
 await expect(page.locator('#settings-panel')).toBeVisible();
 await page.keyboard.press('Escape');
 await column.click();await page.screenshot({path:'test-results/custom-column-menu-dark.png',fullPage:false});
 await page.keyboard.press('Escape');
 await page.setViewportSize({width:390,height:844});
 await column.click();
 const narrow=(await popup.boundingBox())!;
 expect(narrow.x).toBeGreaterThanOrEqual(0);expect(narrow.x+narrow.width).toBeLessThanOrEqual(390);
 expect(narrow.y+narrow.height).toBeLessThanOrEqual(844);
 await page.screenshot({path:'test-results/custom-column-menu-mobile.png',fullPage:false});
});

test('My club search uses the loaded manager club and stays dynamic across saves',async({page})=>{
 const data=structuredClone(fixture);
 data.managed_club={id:41,name:'North FC',manager_name:'Human Manager'};
 data.players=data.players.map((r:any,i:number)=>({...r,Age:i===0?41:r.Age,MyClub:i===0}));
 await setup(page,data);
 const panel=await openSaved(page);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption('builtin-my-club');
 await expect(rows(page)).toHaveCount(1);
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open '+data.players[0].Name);
 await expect(panel.getByText('Current club: North FC.',{exact:false})).toBeVisible();
 await page.getByRole('button',{name:'Apply filters',exact:true}).click();
 await expect(rows(page)).toHaveCount(1);
 for(const name of ['Update search','Rename search','Delete search'])await expect(panel.getByRole('button',{name,exact:true})).toBeDisabled();
 // The built-in refers to MyClub, rather than saving yesterday's club name.
 data.managed_club={id:42,name:'South FC',manager_name:'Human Manager'};
 data.players=data.players.map((r:any,i:number)=>({...r,MyClub:i===1}));
 await page.locator('aside summary').getByText('Save file',{exact:true}).click();
 await page.getByRole('button',{name:'Load save',exact:true}).click();
 await expect(panel.getByText('Current club: South FC.',{exact:false})).toBeVisible();
 await expect(rows(page)).toHaveCount(1);
 await expect(rows(page).first()).toHaveAttribute('aria-label','Open '+data.players[1].Name);
 await page.getByRole('button',{name:'Export CSV',exact:true}).click();
 await page.getByRole('button',{name:'Save CSV',exact:true}).click();
 const text=await page.evaluate(()=>(window as any).__exports[0].contents);
 expect(text).toContain(data.players[1].Name);
 expect(text).not.toContain(data.players[0].Name);
});

test('My club search without an employed manager gives no matches and explains why',async({page})=>{
 const data=structuredClone(fixture);
 data.managed_club=null;
 data.players=data.players.map((r:any)=>({...r,MyClub:null}));
 await setup(page,data);
 const panel=await openSaved(page);
 await panel.getByLabel('Saved searches',{exact:true}).selectOption('builtin-my-club');
 await expect(rows(page)).toHaveCount(0);
 await expect(panel.getByText('No current club detected',{exact:false})).toBeVisible();
});

test('weekly wages use display currency in the table, player report and export',async({page})=>{
 const data=structuredClone(fixture);
 data.players=data.players.map((r:any,i:number)=>({...r,Wage:i===0?1300000:null,WeeklyWage:i===0?25000:null}));
 await setup(page,data);
 await page.getByRole('button',{name:'Settings',exact:true}).click();
 await page.getByLabel('Currency',{exact:true}).selectOption('USD');
 await page.keyboard.press('Escape');
 await expect(page.getByRole('columnheader',{name:'Weekly wage',exact:false})).toBeVisible();
 await expect(page.getByRole('row',{name:'Open '+data.players[0].Name,exact:true})).toContainText('$25,000');
 await page.getByRole('button',{name:'Export CSV',exact:true}).click();
 await page.getByRole('button',{name:'Save CSV',exact:true}).click();
 const text=await page.evaluate(()=>(window as any).__exports[0].contents);
 expect(text).toContain('WeeklyWage');expect(text).toContain('"25000"');expect(text).toContain('"1300000"');
 await page.getByRole('row',{name:'Open '+data.players[0].Name,exact:true}).click();
 await expect(page.getByText('Weekly wage',{exact:true})).toBeVisible();
 await expect(page.getByText('Annual wage',{exact:true})).toHaveCount(0);
});

test('removed loan-fee columns and saved filters do not return after migration',async({page})=>{
 await page.addInitScript(()=>localStorage.setItem('foxy-columns-v7',JSON.stringify(['Club','CA','SuggestedLoanFee','SuggestedWeeklyLoanFee','WeeklyWage'])));
 await setup(page);
 await expect(page.getByRole('columnheader',{name:/loan fee/i})).toHaveCount(0);
 const panel=await openSaved(page);
 await panel.getByLabel('Search name',{exact:true}).fill('Legacy loan filters');
 await panel.getByRole('button',{name:'Save search',exact:true}).click();
 await page.evaluate(()=>{
  const entries=JSON.parse(localStorage.getItem('foxy-saved-searches-v1')!);
  const config=entries[0].configuration;
  config.columns.push('SuggestedLoanFee','SuggestedWeeklyLoanFee');
  config.filters.basis='SuggestedWeeklyLoanFee';config.filters.min=1;config.filters.max=2;
  config.filters.columnRules=[{column:'SuggestedLoanFee',operator:'gte',value:'5000'}];
  config.filters.sort='SuggestedWeeklyLoanFee';config.sort={key:'SuggestedWeeklyLoanFee',asc:false};
  localStorage.setItem('foxy-saved-searches-v1',JSON.stringify(entries));
 });
 await page.reload();
 await page.getByRole('button',{name:'Load save',exact:true}).click();
 await saved(page).getByLabel('Saved searches',{exact:true}).selectOption({label:'Legacy loan filters'});
 await expect(rows(page)).toHaveCount(fixture.players.length);
 await expect(page.getByRole('columnheader',{name:/loan fee/i})).toHaveCount(0);
 await expect(page.getByLabel('Condition 1 column',{exact:true})).toHaveCount(0);
 await expect(page.getByLabel('Filter price by',{exact:true})).toHaveValue('MarketValue');
 await page.getByRole('button',{name:'Export CSV',exact:true}).click();
 await page.getByRole('button',{name:'Save CSV',exact:true}).click();
 const contents=await page.evaluate(()=>(window as any).__exports[0].contents);
 expect(contents).not.toContain('SuggestedLoanFee');expect(contents).not.toContain('SuggestedWeeklyLoanFee');
});
